use std::io::Read;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::adb::{AdbClient, RealAdb, ResolvedDevice};
use crate::batch::{execute_batch, parse_batch_document};
use crate::browser::{
    DEFAULT_CHROME_SOCKET, browser_eval, browser_extract, browser_list_tabs, browser_open,
    run_browser_cdp_bridge, tunnel_add, tunnel_clear, tunnel_list, tunnel_remove,
};
use crate::comms::{
    call_answer, call_dial, call_end, call_place, call_status, contacts_list, msg_open_app,
    sms_draft, sms_list_with_options, sms_send,
};
use crate::conditions::{battery_reset, battery_set, battery_status, net_set, net_status};
use crate::dashcam::{DashcamConfig, run_dashcam};
#[cfg(feature = "ios")]
use crate::devices::{TargetDevice, resolve_target_device};
use crate::devices::{
    alias_list_multi, alias_remove, alias_set_multi, list_all_devices_report,
    resolve_device_with_aliases,
};
use crate::diagnostics::{fetch_package_logs, fetch_vitals};
use crate::digest::{
    DigestOptions, format_digest_text, parse_pkg_filters, run_digest, run_digest_follow,
    validate_digest_options,
};
use crate::doctor::run_doctor_with_state_dir;
use crate::driver::{PhoneDriver, parse_field_assignment_at};
use crate::errors::{EXIT_ERROR, EXIT_OK, PhontrolError, Result};
use crate::fleet::{
    resolve_fleet_serials_with_aliases, run_fleet_exec, run_fleet_macro, run_fleet_status,
};
use crate::intents::share_content_with_component;
use crate::ios::DevicePlatform;
use crate::macro_rec::{macro_record_step, macro_run, macro_start, macro_status, macro_stop};
use crate::mcp::run_mcp_stdio;
use crate::media::{
    MAX_RECORD_SECONDS, push_media, record_discard, record_start, record_status, record_stop,
};
use crate::mirror::{MirrorConfig, run_mirror_server};
use crate::notifications::{fetch_notifications, wait_for_otp};
use crate::ocr::run_ocr_with_backend;
use crate::popups::dismiss_popups;
use crate::session::{format_session_summary, session_start, session_status, session_stop};
use crate::skill::{BUNDLED_SKILL_MD, install_skill};
use crate::state::{DeviceStateStore, resolve_state_dir};
use crate::u2::setup_device_helper;
use crate::vision::parse_scales;
#[cfg(feature = "ios")]
use crate::watch::inspect_pixel_in_image;
use crate::watch::{WatchSpec, diff_screenshots, inspect_pixel, run_watch};

#[derive(Parser, Debug)]
#[command(
    name = "phontrol",
    version,
    about = "Give your AI agents a real phone — pure-Rust Android & iOS CLI to use any app while keeping context windows lean."
)]
pub struct Cli {
    /// Target device serial, iOS UDID, or local alias (or PHONTROL_SERIAL).
    #[arg(short = 's', long = "serial", global = true)]
    pub serial: Option<String>,

    /// Filter device platform: android, ios, or ios-sim (or PHONTROL_PLATFORM).
    #[arg(long = "platform", global = true, value_parser = ["android", "ios", "ios-sim"])]
    pub platform: Option<String>,

    /// Emit machine-readable JSON envelopes.
    #[arg(long = "json", global = true)]
    pub as_json: bool,

    /// Override per-device state directory.
    #[arg(long = "state-dir", global = true)]
    pub state_dir: Option<PathBuf>,

    /// Seconds to wait for per-device lock.
    #[arg(long = "lock-timeout", default_value_t = 30.0, global = true)]
    pub lock_timeout: f64,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List attached ADB devices (use --details for stable hardware_serial, Android version, IPs, battery, and aliases).
    Devices {
        /// Query each online device in parallel for hardware_serial, device_key, Android version, IPs, battery, and lock state.
        #[arg(long)]
        details: bool,
    },
    /// Manage friendly local device aliases (usable anywhere `-s/--serial`, `PHONTROL_SERIAL`, or `fleet --serials` is accepted).
    Alias {
        #[command(subcommand)]
        sub: AliasCmd,
    },
    /// Inspect foreground app, display size, rotation, power, and lock state.
    Status,
    /// Zero-mutation check of ADB, device auth, screen lock, IME, u2 server, and OCR backend.
    Doctor {
        /// Exit non-zero if any check warns (in addition to failures).
        #[arg(long)]
        strict: bool,
    },
    /// Download (SHA-256 verified) and install the optional MIT u2 helper APK for Unicode/emoji IME and fast JSON-RPC.
    Setup {
        /// Use a local u2.apk path instead of downloading.
        #[arg(long)]
        apk: Option<PathBuf>,
    },
    /// Print or install the bundled agent SKILL.md.
    Skill {
        #[command(subcommand)]
        sub: SkillCmd,
    },
    /// Capture compact [epoch.n] UI tree (+ optional OCR, interactive filter, and delta diffs).
    Screen(Box<ScreenArgs>),
    /// Tap a verified ref (<epoch>.<n>) or coordinates (x,y).
    Tap {
        target: String,
        #[arg(long = "long")]
        long_ms: Option<u32>,
        #[arg(long)]
        double: bool,
        #[arg(long = "no-verify")]
        no_verify: bool,
        #[arg(long)]
        strict_bounds: bool,
        /// Capture an inline post-action screen diff in the same turn.
        #[arg(long)]
        after: bool,
        #[arg(long, default_value_t = 350)]
        after_ms: u64,
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// Press and hold a ref (<epoch>.<n>) or coordinates (x,y).
    Hold {
        target: String,
        #[arg(long = "ms", default_value_t = 1000)]
        duration_ms: u32,
        #[arg(long = "no-verify")]
        no_verify: bool,
        #[arg(long)]
        strict_bounds: bool,
        /// Capture an inline post-action screen diff in the same turn.
        #[arg(long)]
        after: bool,
        #[arg(long, default_value_t = 350)]
        after_ms: u64,
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// Find text in UI tree (or OCR) and tap it in a single turn.
    #[command(name = "tap-text")]
    TapText(Box<TapTextArgs>),
    /// Search the current screen for text without tapping; returns live [epoch.n] refs and coordinates.
    #[command(name = "find-text")]
    FindText {
        query: String,
        #[arg(long)]
        exact: bool,
        #[arg(long)]
        ocr: bool,
        #[arg(long)]
        ocr_fallback: bool,
        #[arg(long, default_value_t = 50)]
        max_matches: usize,
    },
    /// Scroll step-by-step until matching text appears (stopping early at end-of-list) and optionally tap it.
    #[command(name = "scroll-to")]
    ScrollTo(Box<ScrollToArgs>),
    /// 1-call deterministic state assertion (exits 0 if all predicates pass, 2 on failure).
    Assert(Box<AssertArgs>),
    /// Fill multiple labeled form inputs in 1 turn with upfront preflight matching and optional submit.
    Fill(Box<FillArgs>),
    /// Locate an icon or sprite template PNG on the current screen (and optionally tap it).
    #[command(name = "find-image")]
    FindImage {
        template_path: PathBuf,
        #[arg(long, default_value_t = 0.85)]
        threshold: f64,
        #[arg(long)]
        crop: Option<String>,
        #[arg(long, default_value = "1.0")]
        scales: String,
        #[arg(long)]
        tap: bool,
        #[arg(long = "long")]
        long_ms: Option<u32>,
    },
    /// Scroll a list and collect overlap-deduplicated items in one call.
    #[command(name = "read-list")]
    ReadList {
        #[arg(long, default_value = "down", value_parser = ["down", "up"])]
        direction: String,
        #[arg(long, default_value_t = 5)]
        max_screens: usize,
        #[arg(long, default_value_t = 200)]
        max_items: usize,
        #[arg(long, default_value_t = 0.6)]
        distance: f64,
    },
    /// Execute a validated JSON sequence of steps under one device lock.
    Batch {
        /// Path to JSON file, or '-' to read from stdin.
        source: String,
        #[arg(long)]
        continue_on_error: bool,
    },
    /// Record CLI actions into a JSON macro and replay them with zero LLM turns.
    Macro {
        #[command(subcommand)]
        sub: MacroCmd,
    },
    /// Swipe from x1,y1 to x2,y2.
    Swipe {
        start: String,
        end: String,
        #[arg(long = "ms", default_value_t = 300)]
        duration_ms: u32,
        /// Capture an inline post-action screen diff in the same turn.
        #[arg(long)]
        after: bool,
        #[arg(long, default_value_t = 350)]
        after_ms: u64,
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// Drag smoothly from x1,y1 to x2,y2.
    Drag {
        start: String,
        end: String,
        #[arg(long = "ms", default_value_t = 650)]
        duration_ms: u32,
    },
    /// Scroll the screen in a direction.
    Scroll {
        #[arg(value_parser = ["up", "down", "left", "right"])]
        direction: String,
        #[arg(long, default_value_t = 0.6)]
        distance: f64,
        #[arg(long = "ms", default_value_t = 350)]
        duration_ms: u32,
        /// Capture an inline post-action screen diff in the same turn.
        #[arg(long)]
        after: bool,
        #[arg(long, default_value_t = 350)]
        after_ms: u64,
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// Type full Unicode/emoji text via AdbKeyboard without touching clipboard.
    Type {
        text: String,
        #[arg(long = "ref")]
        ref_str: Option<String>,
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        enter: bool,
        #[arg(long = "no-verify")]
        no_verify: bool,
        #[arg(long)]
        allow_ascii_fallback: bool,
        /// Capture an inline post-action screen diff in the same turn.
        #[arg(long)]
        after: bool,
        #[arg(long, default_value_t = 350)]
        after_ms: u64,
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// Press a hardware/navigation key (home, back, enter, recents, power, volup, voldown, KEYCODE_*).
    Key {
        key_name: String,
        /// Capture an inline post-action screen diff in the same turn.
        #[arg(long)]
        after: bool,
        #[arg(long, default_value_t = 350)]
        after_ms: u64,
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// Open a URL, deep link, or content:// URI via ACTION_VIEW.
    Open {
        uri: String,
        #[arg(long)]
        mime: Option<String>,
        #[arg(long)]
        pkg: Option<String>,
    },
    /// Push media (if provided) and share file/text directly to an app via ACTION_SEND.
    Share(Box<ShareArgs>),
    /// Detect and safely dismiss Android permission dialogs and nag modals.
    Popup {
        #[command(subcommand)]
        sub: PopupCmd,
    },
    /// Extract a verification/2FA OTP code from active or incoming notifications.
    Otp {
        #[arg(long = "from")]
        sender_filter: Option<String>,
        #[arg(long = "pkg")]
        pkg_filter: Option<String>,
        #[arg(long, default_value_t = 30.0)]
        timeout: f64,
        #[arg(long, default_value_t = 1.0)]
        interval: f64,
        #[arg(long)]
        since_now: bool,
        #[arg(long, default_value_t = 4)]
        min_digits: usize,
        #[arg(long, default_value_t = 8)]
        max_digits: usize,
    },
    /// Wait until device UI or video frame satisfies all given predicates.
    Wait(Box<WaitArgs>),
    /// Capture a screenshot with optional Set-of-Mark annotations, coordinate grid, and crop.
    Shot(Box<ShotArgs>),
    /// Run local OCR (macOS Vision or Tesseract fallback) on any local PNG/JPG image.
    Ocr { image_path: PathBuf },
    /// Push a local file onto the device (use --gallery to index into MediaStore).
    Push {
        local_path: PathBuf,
        remote_path: Option<String>,
        #[arg(long)]
        gallery: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(long, default_value_t = 5.0)]
        index_timeout: f64,
    },
    /// Pull a file from the device to the local filesystem.
    Pull {
        remote_path: String,
        local_path: PathBuf,
    },
    /// App lifecycle management.
    App {
        #[command(subcommand)]
        sub: AppCmd,
    },
    /// Read active posted notifications.
    Notifications {
        #[arg(long = "max", default_value_t = 30)]
        max_items: usize,
        #[arg(long = "pkg")]
        pkg_filter: Option<String>,
        #[arg(long)]
        redact: bool,
    },
    /// 1-call stateful rollup of app notifications, new SMS, call state, and health alerts (+ zero-token --follow).
    Digest(Box<DigestArgs>),
    /// Explicit opt-in clipboard get/set.
    Clipboard {
        #[command(subcommand)]
        sub: ClipboardCmd,
    },
    /// Switch display rotation (auto, portrait, landscape, 0, 90, 180, 270).
    Rotate { mode: String },
    /// Switch Android UI night mode (light, dark, auto).
    Theme {
        #[arg(value_parser = ["light", "dark", "auto"])]
        mode: String,
    },
    /// Inspect or simulate network conditions (Wi-Fi, mobile data, VPN, offline/online).
    Net {
        #[command(subcommand)]
        sub: NetCmd,
    },
    /// Open or close the notification shade (Android statusbar / iOS top-edge swipe).
    Shade {
        #[command(subcommand)]
        sub: ShadeCmd,
    },
    /// Inspect or mock Android battery state for QA testing (zero root).
    Battery {
        #[command(subcommand)]
        sub: BatteryCmd,
    },
    /// Run QA/game-testing capture sessions (video + vitals + crash/ANR bundle).
    Session {
        #[command(subcommand)]
        sub: SessionCmd,
    },
    /// Multi-process + crash + ANR attributed logcat for a package.
    Logs {
        package: String,
        #[arg(long, default_value_t = 60)]
        since: u64,
        #[arg(long = "lines", default_value_t = 120)]
        max_lines: usize,
        #[arg(long = "level", default_value = "I", value_parser = ["V", "D", "I", "W", "E", "F"])]
        min_level: String,
        #[arg(long)]
        crash_only: bool,
        #[arg(long)]
        strict_attribution: bool,
    },
    /// Inspect battery, thermals, display, memory PSS, and HWUI gfxinfo.
    Vitals {
        #[arg(long)]
        pkg: Option<String>,
    },
    /// Durable screenrecord capture with strict ISO BMFF MP4 validation.
    Record {
        #[command(subcommand)]
        sub: RecordCmd,
    },
    /// Wake the device and swipe past lock screen if unlocked.
    Wake,
    /// Configure stay_on_while_plugged_in (off, ac, usb, wireless, true).
    Stayon {
        #[arg(value_parser = ["off", "ac", "usb", "wireless", "true"])]
        mode: String,
    },
    /// Enable or disable ADB over TCP/IP Wi-Fi.
    Wifi {
        #[command(subcommand)]
        sub: WifiCmd,
    },
    /// IME recovery helpers.
    Ime {
        #[command(subcommand)]
        sub: ImeCmd,
    },
    /// Per-device ref state helpers.
    State {
        #[command(subcommand)]
        sub: StateCmd,
    },
    /// Live local browser MJPEG mirror with [ref] overlays, coordinates, and live agent tap ripples.
    Mirror(Box<MirrorArgs>),
    /// Sample pixel RGB/hex at coordinates (x,y) and optionally assert an expected #RRGGBB color.
    Pixel {
        coord: String,
        #[arg(long, default_value_t = 0)]
        radius: u32,
        #[arg(long)]
        expect: Option<String>,
        #[arg(long, default_value_t = 20.0)]
        tolerance: f64,
    },
    /// Visual regression diff between two screenshots with optional highlighted diff PNG output.
    #[command(name = "diff-shot")]
    DiffShot {
        before: PathBuf,
        after: PathBuf,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, default_value_t = 10)]
        threshold: u8,
        #[arg(long)]
        crop: Option<String>,
    },
    /// Zero-token reactive watcher: monitor for image, text, or pixel color and run an instant action.
    Watch(Box<WatchArgs>),
    /// Rolling in-memory frame + crash/ANR dashcam capture (works on Unity/Godot/Vulkan games).
    Dashcam(Box<DashcamArgs>),
    /// Parallel multi-phone fleet control across attached Android devices.
    Fleet {
        #[command(subcommand)]
        sub: FleetCmd,
    },
    /// Place/dial/answer/end phone calls and inspect telephony state without screen capture.
    Call {
        #[command(subcommand)]
        sub: CallCmd,
    },
    /// Read SMS inbox/sent directly (no screen capture), draft messages, or send with --confirm.
    Sms {
        #[command(subcommand)]
        sub: SmsCmd,
    },
    /// List or search phone contacts directly via Android content provider (no screen capture).
    Contacts {
        #[command(subcommand)]
        sub: ContactsCmd,
    },
    /// Open prefilled WhatsApp or Telegram chats via deep links.
    Msg {
        #[command(subcommand)]
        sub: MsgCmd,
    },
    /// Control real mobile Chrome via DevTools Protocol (CDP): open URLs, list tabs, extract DOM/text, eval JS, or expose a local CDP bridge.
    Browser {
        #[command(subcommand)]
        sub: BrowserCmd,
    },
    /// Manage ADB reverse port-forwards so apps/Chrome on the phone can reach local dev servers on your computer.
    Tunnel {
        #[command(subcommand)]
        sub: TunnelCmd,
    },
    /// Opt-in stdio JSON-RPC 2.0 MCP server for MCP-only clients (Claude Desktop, Cursor, etc.).
    Mcp,
    /// Run an unrestricted raw command via `adb shell` (explicit escape hatch).
    Shell {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Internal warm iOS CoreDevice session daemon (auto-spawned on demand).
    #[command(name = "__ios-daemon", hide = true)]
    IosDaemon {
        #[arg(long)]
        udid: String,
    },
}

#[derive(Args, Debug)]
pub struct ScreenArgs {
    #[arg(long)]
    pub diff: bool,
    #[arg(long, default_value = "default")]
    pub session: String,
    #[arg(long)]
    pub ocr: bool,
    #[arg(long)]
    pub ocr_auto: bool,
    #[arg(long, default_value_t = 120)]
    pub max_elements: usize,
    #[arg(long)]
    pub all: bool,
    /// Show only interactive controls (clickable/editable/checkable/scrollable) to cut feed tokens.
    #[arg(short = 'i', long)]
    pub interactive: bool,
    #[arg(long)]
    pub strict_capture: bool,
    #[arg(long)]
    pub shot: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct TapTextArgs {
    pub query: String,
    #[arg(long)]
    pub exact: bool,
    #[arg(long)]
    pub ocr: bool,
    #[arg(long)]
    pub ocr_fallback: bool,
    #[arg(long)]
    pub index: Option<usize>,
    #[arg(long = "long")]
    pub long_ms: Option<u32>,
    #[arg(long)]
    pub double: bool,
    /// Capture an inline post-action screen diff in the same turn.
    #[arg(long)]
    pub after: bool,
    #[arg(long, default_value_t = 350)]
    pub after_ms: u64,
    #[arg(long, default_value = "default")]
    pub session: String,
}

#[derive(Args, Debug)]
pub struct ScrollToArgs {
    pub query: String,
    #[arg(long, default_value = "down", value_parser = ["down", "up", "left", "right"])]
    pub direction: String,
    #[arg(long, default_value_t = 6)]
    pub max_scrolls: usize,
    #[arg(long, default_value_t = 0.6)]
    pub distance: f64,
    #[arg(long)]
    pub exact: bool,
    #[arg(long)]
    pub ocr: bool,
    #[arg(long)]
    pub tap: bool,
    /// Capture an inline post-action screen diff in the same turn.
    #[arg(long)]
    pub after: bool,
    #[arg(long, default_value_t = 350)]
    pub after_ms: u64,
    #[arg(long, default_value = "default")]
    pub session: String,
}

#[derive(Args, Debug)]
pub struct AssertArgs {
    /// Require text to be present on screen (repeatable).
    #[arg(long = "text")]
    pub text: Vec<String>,
    /// Require text to be absent from screen (repeatable).
    #[arg(long = "gone")]
    pub gone: Vec<String>,
    /// Require foreground package to equal this package name.
    #[arg(long)]
    pub pkg: Option<String>,
    /// Require foreground package NOT to equal this package name.
    #[arg(long = "not-pkg")]
    pub not_pkg: Option<String>,
    /// Require device screen to be unlocked.
    #[arg(long)]
    pub unlocked: bool,
    /// Include local OCR alongside UI accessibility text.
    #[arg(long)]
    pub ocr: bool,
}

#[derive(Args, Debug)]
pub struct FillArgs {
    /// Repeatable `Label=Value` assignment matched against input label, hint, or resource-id tail.
    #[arg(long = "field", required = true)]
    pub fields: Vec<String>,
    /// Optional clickable submit button label to tap after all fields are filled.
    #[arg(long)]
    pub submit: Option<String>,
    /// Clear each field before typing.
    #[arg(long)]
    pub clear: bool,
    #[arg(long)]
    pub allow_ascii_fallback: bool,
    /// Capture an inline post-action screen diff in the same turn.
    #[arg(long)]
    pub after: bool,
    #[arg(long, default_value_t = 350)]
    pub after_ms: u64,
    #[arg(long, default_value = "default")]
    pub session: String,
}

#[derive(Args, Debug)]
pub struct ShareArgs {
    pub file_path: Option<PathBuf>,
    #[arg(long = "to")]
    pub to_pkg: Option<String>,
    /// Explicit Android component target (`pkg/.Activity` or `pkg/full.Class`) to bypass ResolverActivity choosers.
    #[arg(long)]
    pub component: Option<String>,
    #[arg(long)]
    pub text: Option<String>,
    #[arg(long)]
    pub mime: Option<String>,
    #[arg(long)]
    pub remote: Option<String>,
    #[arg(long)]
    pub no_overwrite: bool,
    #[arg(long, default_value_t = 6.0)]
    pub index_timeout: f64,
}

#[derive(Args, Debug)]
pub struct WaitArgs {
    #[arg(long)]
    pub text: Option<String>,
    /// Match as soon as ANY of these texts appear on screen (repeatable).
    #[arg(long = "any-text")]
    pub any_text: Vec<String>,
    #[arg(long)]
    pub gone: Option<String>,
    #[arg(long)]
    pub pkg: Option<String>,
    /// Match when foreground package is no longer this package name.
    #[arg(long = "not-pkg")]
    pub not_pkg: Option<String>,
    #[arg(long)]
    pub settle: bool,
    #[arg(long)]
    pub stable_frame: bool,
    #[arg(long)]
    pub change: bool,
    #[arg(long)]
    pub crop: Option<String>,
    #[arg(long)]
    pub ocr: bool,
    #[arg(long)]
    pub allow_blank: bool,
    #[arg(long, default_value_t = 3)]
    pub samples: usize,
    #[arg(long, default_value_t = 1.5)]
    pub threshold: f64,
    #[arg(long, default_value_t = 0.3)]
    pub interval: f64,
    #[arg(long, default_value_t = 30.0)]
    pub timeout: f64,
}

#[derive(Args, Debug)]
pub struct ShotArgs {
    pub out_path: PathBuf,
    #[arg(long, default_value_t = 1280)]
    pub max_dim: u32,
    #[arg(long, default_value_t = 80)]
    pub quality: u8,
    #[arg(long)]
    pub raw: bool,
    #[arg(long)]
    pub annotate: bool,
    #[arg(long)]
    pub ocr: bool,
    #[arg(long)]
    pub grid: bool,
    #[arg(long, default_value_t = 200)]
    pub grid_step: u32,
    #[arg(long)]
    pub crop: Option<String>,
}

#[derive(Args, Debug)]
pub struct DigestArgs {
    /// Return only updates since the last cursor checkpoint.
    #[arg(long)]
    pub since_last: bool,
    /// Named cursor for independent agent polling loops.
    #[arg(long, default_value = "default")]
    pub cursor: String,
    /// Read without advancing the cursor.
    #[arg(long)]
    pub peek: bool,
    /// Clear the cursor before collecting.
    #[arg(long)]
    pub reset: bool,
    /// Comma-separated package filter (e.g. com.twitter.android,com.whatsapp).
    #[arg(long)]
    pub pkg: Option<String>,
    /// Redact notification and SMS bodies while preserving dedup fingerprints.
    #[arg(long)]
    pub redact: bool,
    /// Maximum notifications / SMS items returned per call (1..=100).
    #[arg(long, default_value_t = 50)]
    pub max_items: usize,
    /// Skip querying the Android SMS provider.
    #[arg(long)]
    pub no_sms: bool,
    /// Poll continuously and emit/append only when new updates arrive (zero-token watcher).
    #[arg(long)]
    pub follow: bool,
    /// Poll interval in seconds for --follow (0.2..=3600).
    #[arg(long, default_value_t = 15.0)]
    pub interval: f64,
    /// Optional max duration in seconds for --follow.
    #[arg(long)]
    pub duration: Option<f64>,
    /// Append JSONL digest events to a file (0600 permissions; requires --follow).
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct MirrorArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,
    #[arg(long, default_value_t = 8787)]
    pub port: u16,
    #[arg(long, default_value_t = 4)]
    pub fps: u32,
    #[arg(long, default_value_t = 900)]
    pub max_dim: u32,
    #[arg(long, default_value_t = 75)]
    pub quality: u8,
    #[arg(long)]
    pub grid: bool,
    #[arg(long, default_value_t = 200)]
    pub grid_step: u32,
    #[arg(long)]
    pub interactive: bool,
    /// Explicit opt-in to bind mirror to a non-loopback address (unencrypted HTTP).
    #[arg(long)]
    pub allow_remote: bool,
    #[arg(long)]
    pub duration: Option<f64>,
}

#[derive(Args, Debug)]
pub struct WatchArgs {
    #[arg(long)]
    pub on_image: Option<PathBuf>,
    #[arg(long)]
    pub on_text: Option<String>,
    #[arg(long)]
    pub on_color: Option<String>,
    #[arg(long)]
    pub ocr: bool,
    #[arg(long)]
    pub crop: Option<String>,
    #[arg(long, default_value = "1.0")]
    pub scales: String,
    #[arg(long, default_value_t = 0.85)]
    pub threshold: f64,
    #[arg(long, default_value_t = 20.0)]
    pub tolerance: f64,
    #[arg(long = "then", default_value = "none")]
    pub then_action: String,
    #[arg(long, default_value_t = 0.5)]
    pub interval: f64,
    #[arg(long, default_value_t = 1.0)]
    pub cooldown: f64,
    #[arg(long, default_value_t = 1)]
    pub max_triggers: usize,
    #[arg(long, default_value_t = 60.0)]
    pub timeout: f64,
}

#[derive(Args, Debug)]
pub struct DashcamArgs {
    pub out_dir: PathBuf,
    #[arg(long)]
    pub pkg: Option<String>,
    #[arg(long, default_value_t = 30.0)]
    pub buffer_secs: f64,
    #[arg(long, default_value_t = 60.0)]
    pub duration: f64,
    #[arg(long, default_value_t = 2.0)]
    pub fps: f64,
    #[arg(long, default_value_t = 720)]
    pub max_dim: u32,
    #[arg(long, default_value_t = 75)]
    pub quality: u8,
    #[arg(long)]
    pub stop_on_crash: bool,
}

#[derive(Subcommand, Debug)]
pub enum AliasCmd {
    /// Save or update a local alias for a device serial (records hardware_serial when online so USB/Wi-Fi switches auto-resolve).
    Set {
        name: String,
        serial: String,
        /// Allow saving an alias even if the target serial is not currently attached/online.
        #[arg(long)]
        allow_offline: bool,
    },
    /// List saved local device aliases and their live online status.
    List,
    /// Remove a saved local device alias.
    Remove { name: String },
}

#[derive(Subcommand, Debug)]
pub enum SkillCmd {
    /// Print bundled SKILL.md to stdout.
    Print,
    /// Install bundled SKILL.md into ~/.agents/skills and/or ~/.claude/skills.
    Install {
        #[arg(long, default_value = "both", value_parser = ["agents", "claude", "both"])]
        target: String,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum MacroCmd {
    Start {
        out_path: PathBuf,
        #[arg(long)]
        overwrite: bool,
    },
    Status,
    Stop {
        #[arg(long)]
        discard: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(long)]
        allow_truncated: bool,
    },
    Run {
        path: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        continue_on_error: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum PopupCmd {
    Dismiss {
        #[arg(long, default_value = "allow", value_parser = ["allow", "deny", "dismiss"])]
        policy: String,
        #[arg(long = "max", default_value_t = 3)]
        max_dialogs: usize,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum AppCmd {
    Install {
        apk_path: PathBuf,
        #[arg(long)]
        no_replace: bool,
        #[arg(long)]
        no_grant: bool,
    },
    Uninstall {
        package: String,
    },
    Launch {
        package: String,
    },
    Stop {
        package: String,
    },
    Clear {
        package: String,
    },
    List {
        #[arg(short = '3', long)]
        third_party: bool,
    },
    Current,
}

#[derive(Subcommand, Debug)]
pub enum ClipboardCmd {
    Get,
    Set { text: String },
}

#[derive(Subcommand, Debug)]
pub enum ShadeCmd {
    /// Expand the notification shade (Android `cmd statusbar expand-notifications` / iOS top-edge swipe).
    Open,
    /// Collapse the notification shade (Android `cmd statusbar collapse` / iOS bottom-edge swipe).
    Close,
}

#[derive(Subcommand, Debug)]
pub enum NetCmd {
    Status,
    Wifi {
        #[arg(value_parser = ["on", "off"])]
        state: String,
        #[arg(long)]
        force: bool,
    },
    Data {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    Offline {
        #[arg(long)]
        force: bool,
    },
    Online,
    Reset,
}

#[derive(Subcommand, Debug)]
pub enum BatteryCmd {
    Status,
    Set(BatterySetArgs),
    Reset,
}

#[derive(Args, Debug)]
pub struct BatterySetArgs {
    #[arg(long)]
    pub level: Option<u8>,
    #[arg(long, value_parser = ["charging", "discharging", "not-charging", "full"])]
    pub status: Option<String>,
    #[arg(long)]
    pub unplug: bool,
}

#[derive(Subcommand, Debug)]
pub enum SessionCmd {
    Start {
        out_dir: PathBuf,
        #[arg(long)]
        pkg: Option<String>,
        #[arg(long)]
        record: bool,
        #[arg(long, default_value_t = MAX_RECORD_SECONDS)]
        max_seconds: u32,
        #[arg(long, default_value_t = 4_000_000)]
        bit_rate: u32,
        #[arg(long)]
        size: Option<String>,
    },
    Status,
    Stop {
        out_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum RecordCmd {
    Start {
        out_path: PathBuf,
        #[arg(long, default_value_t = MAX_RECORD_SECONDS)]
        time_limit: u32,
        #[arg(long, default_value_t = 4_000_000)]
        bit_rate: u32,
        #[arg(long)]
        size: Option<String>,
        #[arg(long)]
        overwrite: bool,
    },
    Status,
    Stop {
        out_path: Option<PathBuf>,
        #[arg(long)]
        overwrite: bool,
    },
    Discard,
}

#[derive(Subcommand, Debug)]
pub enum CallCmd {
    /// Inspect current call state (idle/ringing/offhook) and cellular registration.
    Status,
    /// Open the dialer prefilled with a phone number (does not place the call).
    Dial { number: String },
    /// Immediately place a phone call (requires explicit --confirm safety flag).
    Place {
        number: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Answer an incoming ringing call.
    Answer,
    /// Hang up / end the active call.
    End,
}

#[derive(Subcommand, Debug)]
pub enum SmsCmd {
    /// Read SMS messages directly from Android's SMS provider (zero screen capture).
    /// Pass --include-mms to merge MMS and mirrored Google Messages RCS text; use `digest` or `notifications` for live RCS across all Android versions.
    List {
        #[arg(long = "box", default_value = "inbox", value_parser = ["inbox", "sent", "all"])]
        box_name: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long = "from")]
        from_filter: Option<String>,
        /// Also query content://mms (+ text/plain parts & addresses) to include MMS and mirrored Google Messages RCS text.
        #[arg(long = "include-mms")]
        include_mms: bool,
    },
    /// Open the SMS composer prefilled with recipient and body (does not send).
    Draft { number: String, body: String },
    /// Open the SMS composer and tap Send (requires explicit --confirm safety flag).
    Send {
        number: String,
        body: String,
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ContactsCmd {
    /// List phone contacts directly (zero screen capture).
    List {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Search phone contacts by name or number.
    Search {
        query: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Subcommand, Debug)]
pub enum MsgCmd {
    /// Open a prefilled WhatsApp chat (`https://wa.me/...`).
    Whatsapp {
        number: String,
        #[arg(default_value = "")]
        text: String,
    },
    /// Open a prefilled Telegram chat (`https://t.me/...`).
    Telegram {
        target: String,
        #[arg(default_value = "")]
        text: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum BrowserCmd {
    /// Open an http/https URL in mobile Chrome (or custom browser package).
    Open {
        url: String,
        #[arg(long)]
        pkg: Option<String>,
    },
    /// List open mobile Chrome tabs directly over ADB Chrome DevTools Protocol.
    Tabs {
        #[arg(long, default_value = DEFAULT_CHROME_SOCKET)]
        socket: String,
    },
    /// Evaluate a JavaScript expression in an open mobile Chrome tab via CDP.
    Eval {
        expression: String,
        #[arg(long)]
        tab: Option<String>,
        #[arg(long, default_value = DEFAULT_CHROME_SOCKET)]
        socket: String,
        #[arg(long, default_value_t = 15.0)]
        timeout: f64,
    },
    /// Extract rendered page title, URL, and text from mobile Chrome (zero screenshots/OCR).
    Text {
        #[arg(long)]
        tab: Option<String>,
        #[arg(long, default_value = DEFAULT_CHROME_SOCKET)]
        socket: String,
        #[arg(long, default_value_t = 20_000)]
        max_chars: usize,
        #[arg(long, default_value_t = 15.0)]
        timeout: f64,
    },
    /// Extract outer HTML from mobile Chrome via CDP.
    Html {
        #[arg(long)]
        tab: Option<String>,
        #[arg(long, default_value = DEFAULT_CHROME_SOCKET)]
        socket: String,
        #[arg(long, default_value_t = 100_000)]
        max_chars: usize,
        #[arg(long, default_value_t = 15.0)]
        timeout: f64,
    },
    /// Expose mobile Chrome's DevTools socket on 127.0.0.1:<port> for Playwright / agent-browser / DevTools.
    Cdp {
        #[arg(long, default_value_t = 9222)]
        port: u16,
        #[arg(long, default_value = DEFAULT_CHROME_SOCKET)]
        socket: String,
        #[arg(long)]
        duration: Option<f64>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TunnelCmd {
    /// Forward device tcp:<device_port> to ADB host tcp:<host_port> (adb reverse).
    Add {
        device_port: u16,
        host_port: u16,
        /// Replace an existing mapping on <device_port> (default fails if port is occupied).
        #[arg(long)]
        rebind: bool,
        /// Acknowledge that Android `adb reverse tcp:<port>` may bind 0.0.0.0:<port> across phone interfaces.
        #[arg(long)]
        allow_wildcard: bool,
    },
    /// List active reverse tunnels on the device.
    List,
    /// Remove a reverse tunnel for a device port.
    Remove { device_port: u16 },
    /// Clear all reverse tunnels on the device.
    Clear,
}

#[derive(Subcommand, Debug)]
pub enum FleetCmd {
    /// Query display and battery status across all (or selected) devices in parallel.
    Status {
        #[arg(long)]
        serials: Option<String>,
    },
    /// Replay a JSON macro simultaneously across multiple phones.
    Macro {
        path: PathBuf,
        #[arg(long)]
        serials: Option<String>,
        #[arg(long)]
        continue_on_error: bool,
    },
    /// Execute any phontrol subcommand in parallel across multiple phones.
    Exec {
        #[arg(long)]
        serials: Option<String>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum WifiCmd {
    Enable {
        #[arg(long, default_value_t = 5555)]
        port: u16,
        /// Require a Tailscale WireGuard IP (100.64.0.0/10) instead of LAN Wi-Fi IP.
        #[arg(long)]
        tailscale: bool,
    },
    Disable,
}

#[derive(Subcommand, Debug)]
pub enum ImeCmd {
    Restore,
}

#[derive(Subcommand, Debug)]
pub enum StateCmd {
    Reset,
}

fn sanitize_terminal_text(raw: &str, preserve_newlines: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        if ch == '\n' {
            if preserve_newlines {
                out.push('\n');
            } else {
                out.push(' ');
            }
        } else if ch == '\t' {
            out.push(' ');
        } else if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) {
            continue;
        } else {
            out.push(ch);
        }
    }
    out
}

fn emit_ok(as_json: bool, command: &str, data: Value, text: &str, device: Option<&str>) {
    if as_json {
        let payload = json!({
            "ok": true,
            "command": command,
            "device": device,
            "data": data,
        });
        println!("{}", serde_json::to_string(&payload).unwrap());
    } else if !text.is_empty() {
        println!("{text}");
    }
}

fn emit_err(as_json: bool, command: &str, err: &PhontrolError) -> i32 {
    if as_json {
        let mut eobj = serde_json::Map::new();
        eobj.insert("code".into(), json!(err.code));
        eobj.insert("message".into(), json!(err.message));
        if let Some(ref ls) = err.last_state {
            eobj.insert("last_state".into(), ls.clone());
        }
        let mut payload = json!({
            "ok": false,
            "command": command,
            "error": Value::Object(eobj),
        });
        if let Some(ref d) = err.data {
            payload["data"] = d.clone();
        }
        println!("{}", serde_json::to_string(&payload).unwrap());
    } else {
        eprintln!(
            "error [{}]: {}",
            sanitize_terminal_text(&err.code, false),
            sanitize_terminal_text(&err.message, false)
        );
    }
    err.exit_code
}

fn make_driver(cli: &Cli, timeout_sec: f64) -> Result<(RealAdb, ResolvedDevice, DeviceStateStore)> {
    let adb = RealAdb::new()?;
    let state_dir = resolve_state_dir(cli.state_dir.as_deref());
    let dev = resolve_device_with_aliases(&adb, cli.serial.as_deref(), &state_dir, timeout_sec)?;
    let store = DeviceStateStore::new(state_dir, &dev.device_key)?;
    Ok((adb, dev, store))
}

pub fn run_cli(cli: Cli) -> i32 {
    let as_json = cli.as_json;
    let cmd_name = command_label(&cli.command);
    match dispatch(&cli) {
        Ok(code) => code,
        Err(err) => emit_err(as_json, cmd_name, &err),
    }
}

fn command_label(cmd: &Commands) -> &'static str {
    match cmd {
        Commands::Devices { .. } => "devices",
        Commands::Alias { sub } => match sub {
            AliasCmd::Set { .. } => "alias.set",
            AliasCmd::List => "alias.list",
            AliasCmd::Remove { .. } => "alias.remove",
        },
        Commands::Status => "status",
        Commands::Doctor { .. } => "doctor",
        Commands::Setup { .. } => "setup",
        Commands::Skill { sub } => match sub {
            SkillCmd::Print => "skill.print",
            SkillCmd::Install { .. } => "skill.install",
        },
        Commands::Screen(_) => "screen",
        Commands::Tap { .. } => "tap",
        Commands::Hold { .. } => "hold",
        Commands::TapText(_) => "tap-text",
        Commands::FindText { .. } => "find-text",
        Commands::ScrollTo(_) => "scroll-to",
        Commands::Assert(_) => "assert",
        Commands::Fill(_) => "fill",
        Commands::FindImage { .. } => "find-image",
        Commands::ReadList { .. } => "read-list",
        Commands::Batch { .. } => "batch",
        Commands::Macro { sub } => match sub {
            MacroCmd::Start { .. } => "macro.start",
            MacroCmd::Status => "macro.status",
            MacroCmd::Stop { .. } => "macro.stop",
            MacroCmd::Run { .. } => "macro.run",
        },
        Commands::Swipe { .. } => "swipe",
        Commands::Drag { .. } => "drag",
        Commands::Scroll { .. } => "scroll",
        Commands::Type { .. } => "type",
        Commands::Key { .. } => "key",
        Commands::Open { .. } => "open",
        Commands::Share(_) => "share",
        Commands::Popup { .. } => "popup.dismiss",
        Commands::Otp { .. } => "otp",
        Commands::Wait(_) => "wait",
        Commands::Shot(_) => "shot",
        Commands::Ocr { .. } => "ocr",
        Commands::Push { .. } => "push",
        Commands::Pull { .. } => "pull",
        Commands::App { sub } => match sub {
            AppCmd::Install { .. } => "app.install",
            AppCmd::Uninstall { .. } => "app.uninstall",
            AppCmd::Launch { .. } => "app.launch",
            AppCmd::Stop { .. } => "app.stop",
            AppCmd::Clear { .. } => "app.clear",
            AppCmd::List { .. } => "app.list",
            AppCmd::Current => "app.current",
        },
        Commands::Notifications { .. } => "notifications",
        Commands::Digest(_) => "digest",
        Commands::Clipboard { sub } => match sub {
            ClipboardCmd::Get => "clipboard.get",
            ClipboardCmd::Set { .. } => "clipboard.set",
        },
        Commands::Rotate { .. } => "rotate",
        Commands::Theme { .. } => "theme",
        Commands::Net { sub } => match sub {
            NetCmd::Status => "net.status",
            NetCmd::Wifi { .. } => "net.wifi",
            NetCmd::Data { .. } => "net.data",
            NetCmd::Offline { .. } => "net.offline",
            NetCmd::Online => "net.online",
            NetCmd::Reset => "net.reset",
        },
        Commands::Shade { sub } => match sub {
            ShadeCmd::Open => "shade.open",
            ShadeCmd::Close => "shade.close",
        },
        Commands::Battery { sub } => match sub {
            BatteryCmd::Status => "battery.status",
            BatteryCmd::Set(_) => "battery.set",
            BatteryCmd::Reset => "battery.reset",
        },
        Commands::Session { sub } => match sub {
            SessionCmd::Start { .. } => "session.start",
            SessionCmd::Status => "session.status",
            SessionCmd::Stop { .. } => "session.stop",
        },
        Commands::Logs { .. } => "logs",
        Commands::Vitals { .. } => "vitals",
        Commands::Record { sub } => match sub {
            RecordCmd::Start { .. } => "record.start",
            RecordCmd::Status => "record.status",
            RecordCmd::Stop { .. } => "record.stop",
            RecordCmd::Discard => "record.discard",
        },
        Commands::Wake => "wake",
        Commands::Stayon { .. } => "stayon",
        Commands::Wifi { sub } => match sub {
            WifiCmd::Enable { .. } => "wifi.enable",
            WifiCmd::Disable => "wifi.disable",
        },
        Commands::Ime { .. } => "ime.restore",
        Commands::State { .. } => "state.reset",
        Commands::Mirror(_) => "mirror",
        Commands::Pixel { .. } => "pixel",
        Commands::DiffShot { .. } => "diff-shot",
        Commands::Watch(_) => "watch",
        Commands::Dashcam(_) => "dashcam",
        Commands::Fleet { sub } => match sub {
            FleetCmd::Status { .. } => "fleet.status",
            FleetCmd::Macro { .. } => "fleet.macro",
            FleetCmd::Exec { .. } => "fleet.exec",
        },
        Commands::Call { sub } => match sub {
            CallCmd::Status => "call.status",
            CallCmd::Dial { .. } => "call.dial",
            CallCmd::Place { .. } => "call.place",
            CallCmd::Answer => "call.answer",
            CallCmd::End => "call.end",
        },
        Commands::Sms { sub } => match sub {
            SmsCmd::List { .. } => "sms.list",
            SmsCmd::Draft { .. } => "sms.draft",
            SmsCmd::Send { .. } => "sms.send",
        },
        Commands::Contacts { sub } => match sub {
            ContactsCmd::List { .. } => "contacts.list",
            ContactsCmd::Search { .. } => "contacts.search",
        },
        Commands::Msg { sub } => match sub {
            MsgCmd::Whatsapp { .. } => "msg.whatsapp",
            MsgCmd::Telegram { .. } => "msg.telegram",
        },
        Commands::Browser { sub } => match sub {
            BrowserCmd::Open { .. } => "browser.open",
            BrowserCmd::Tabs { .. } => "browser.tabs",
            BrowserCmd::Eval { .. } => "browser.eval",
            BrowserCmd::Text { .. } => "browser.text",
            BrowserCmd::Html { .. } => "browser.html",
            BrowserCmd::Cdp { .. } => "browser.cdp",
        },
        Commands::Tunnel { sub } => match sub {
            TunnelCmd::Add { .. } => "tunnel.add",
            TunnelCmd::List => "tunnel.list",
            TunnelCmd::Remove { .. } => "tunnel.remove",
            TunnelCmd::Clear => "tunnel.clear",
        },
        Commands::Mcp => "mcp",
        Commands::Shell { .. } => "shell",
        Commands::IosDaemon { .. } => "ios.daemon",
    }
}

fn validate_after_ms(after: bool, after_ms: u64) -> Result<()> {
    if after && after_ms > 5000 {
        return Err(PhontrolError::validation(
            "invalid_after_ms",
            "--after-ms must be in 0..=5000.",
        ));
    }
    Ok(())
}

/// Capture an inline post-action screen diff while preserving the session's existing
/// `interactive_only` / `max_elements` baseline settings and NEVER hiding a completed action
/// if observation fails.
pub fn maybe_attach_after(
    drv: &PhoneDriver,
    res: &mut Value,
    msg: &mut String,
    after: bool,
    after_ms: u64,
    session: &str,
) -> Result<()> {
    if !after {
        return Ok(());
    }
    if after_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(after_ms));
    }
    let prev = drv
        .store
        .peek_refs_readonly()
        .and_then(|s| s.sessions.get(session).cloned());
    let interactive_only = prev.as_ref().is_some_and(|b| b.interactive_only);
    let max_elements = prev.as_ref().map(|b| b.max_elements).unwrap_or(Some(120));

    match drv.capture_screen_with_options(
        true,
        session,
        "off",
        max_elements,
        Some(80),
        false,
        None,
        interactive_only,
    ) {
        Ok(mut diff) => {
            if let Some(rendered) = diff["rendered"].as_str()
                && !rendered.is_empty()
            {
                msg.push('\n');
                msg.push_str(rendered);
            }
            // Keep compact delta JSON on diff/no_change instead of embedding the full tree array.
            if matches!(diff["mode"].as_str(), Some("diff" | "no_change"))
                && let Some(obj) = diff.as_object_mut()
            {
                obj.remove("elements");
                obj.remove("ocr");
            }
            res["action_completed"] = json!(true);
            res["after"] = diff;
        }
        Err(obs_err) => {
            res["action_completed"] = json!(true);
            res["after_error"] = json!({
                "code": obs_err.code,
                "message": obs_err.message,
            });
            msg.push_str(&format!(
                "\n[after observation failed (action completed — do not retry blindly): {} ({})]",
                obs_err.code,
                sanitize_terminal_text(&obs_err.message, false)
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "ios")]
fn dispatch_ios_command(cli: &Cli, drv: &crate::ios::driver::IosDriver) -> Result<i32> {
    let as_json = cli.as_json;
    let lock_to = cli.lock_timeout;
    let ser = drv.serial();
    let plat = drv.info.platform.as_str();

    match &cli.command {
        Commands::Status => {
            let res = drv.status()?;
            let d = &res["display"];
            let text = format!(
                "device={} [{}] {}x{} app={} locked={}",
                ser,
                plat,
                d["width"],
                d["height"],
                d["app_pkg"].as_str().unwrap_or(""),
                d["locked"]
            );
            emit_ok(as_json, "status", res, &text, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Screen(args) => {
            let _g = drv.store.lock(lock_to)?;
            let ocr_mode = if args.ocr {
                "on"
            } else if args.ocr_auto {
                "auto"
            } else {
                "off"
            };
            let max_el = if args.all {
                None
            } else {
                Some(args.max_elements)
            };
            let res =
                drv.capture_screen(args.diff, &args.session, ocr_mode, max_el, args.interactive)?;
            if let Some(ref sp) = args.shot {
                let _ = drv.shot(sp, 1280, 80, false, false, false, 200, None);
            }
            let text = res["rendered"].as_str().unwrap_or("").to_string();
            emit_ok(as_json, "screen", res, &text, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Tap {
            target,
            long_ms,
            double,
            after,
            after_ms,
            session,
            ..
        } => {
            validate_after_ms(*after, *after_ms)?;
            let _g = drv.store.lock(lock_to)?;
            let mut res = drv.tap(target, *long_ms, *double)?;
            let mut msg = format!("tapped {target} on {plat}");
            if *after {
                if *after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(*after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "tap", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Hold {
            target,
            duration_ms,
            after,
            after_ms,
            session,
            ..
        } => {
            validate_after_ms(*after, *after_ms)?;
            let _g = drv.store.lock(lock_to)?;
            let mut res = drv.tap(target, Some(*duration_ms), false)?;
            let mut msg = format!("held {target} for {duration_ms}ms on {plat}");
            if *after {
                if *after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(*after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "hold", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::TapText(a) => {
            validate_after_ms(a.after, a.after_ms)?;
            let _g = drv.store.lock(lock_to)?;
            let ocr_mode = if a.ocr {
                "on"
            } else if a.ocr_fallback {
                "auto"
            } else {
                "off"
            };
            let mut res =
                drv.tap_text(&a.query, a.exact, ocr_mode, a.index, a.long_ms, a.double)?;
            let mut msg = format!("tapped text {:?} on {plat}", a.query);
            if a.after {
                if a.after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(a.after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, &a.session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "tap-text", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::FindText {
            query,
            exact,
            ocr,
            ocr_fallback,
            max_matches,
        } => {
            let ocr_mode = if *ocr {
                "on"
            } else if *ocr_fallback {
                "auto"
            } else {
                "off"
            };
            let res = drv.find_text(query, *exact, ocr_mode, *max_matches)?;
            let text = format!(
                "found {} match(es) for {:?}",
                res["count"].as_u64().unwrap_or(0),
                query
            );
            emit_ok(as_json, "find-text", res, &text, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::ScrollTo(a) => {
            validate_after_ms(a.after, a.after_ms)?;
            let _g = drv.store.lock(lock_to)?;
            let mut res = drv.scroll_to(
                &a.query,
                &a.direction,
                a.max_scrolls,
                a.distance,
                a.exact,
                a.ocr,
                a.tap,
            )?;
            let mut msg = format!(
                "found {:?} after {} scroll(s) (tapped={})",
                a.query, res["scrolls"], res["tapped"]
            );
            if a.after && a.tap {
                if a.after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(a.after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, &a.session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "scroll-to", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Assert(a) => {
            let res = drv.assert_state(
                &a.text,
                &a.gone,
                a.pkg.as_deref(),
                a.not_pkg.as_deref(),
                a.unlocked,
                a.ocr,
            )?;
            emit_ok(as_json, "assert", res, "assertion passed", Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Type {
            text,
            ref_str,
            clear,
            enter,
            after,
            after_ms,
            session,
            ..
        } => {
            validate_after_ms(*after, *after_ms)?;
            let _g = drv.store.lock(lock_to)?;
            let mut res = drv.type_text(text, ref_str.as_deref(), *clear, *enter)?;
            let mut msg = format!(
                "typed {} chars ({})",
                res["typed"],
                res["method"].as_str().unwrap_or("ios")
            );
            if *after {
                if *after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(*after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "type", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Swipe {
            start,
            end,
            duration_ms,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let (x1, y1) = crate::driver::parse_coord(start)?;
            let (x2, y2) = crate::driver::parse_coord(end)?;
            let _g = drv.store.lock(lock_to)?;
            let mut res = drv.swipe_raw(x1, y1, x2, y2, *duration_ms)?;
            let mut msg = format!("swiped {x1},{y1} -> {x2},{y2} ({duration_ms}ms)");
            if *after {
                if *after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(*after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "swipe", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Scroll {
            direction,
            distance,
            after,
            after_ms,
            session,
            ..
        } => {
            validate_after_ms(*after, *after_ms)?;
            let _g = drv.store.lock(lock_to)?;
            let mut res = drv.scroll(direction, *distance)?;
            let mut msg = format!("scrolled {direction}");
            if *after {
                if *after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(*after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "scroll", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Key {
            key_name,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let _g = drv.store.lock(lock_to)?;
            let mut res = drv.key(key_name)?;
            let mut msg = format!("pressed key {key_name}");
            if *after {
                if *after_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(*after_ms));
                }
                if let Ok(diff) = drv.capture_screen(true, session, "off", Some(120), false) {
                    if let Some(r) = diff["rendered"].as_str() {
                        msg.push('\n');
                        msg.push_str(r);
                    }
                    res["action_completed"] = json!(true);
                    res["after"] = diff;
                }
            }
            emit_ok(as_json, "key", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Wait(a) => {
            let res = drv.wait_for(
                a.text.as_deref(),
                &a.any_text,
                a.gone.as_deref(),
                a.pkg.as_deref(),
                a.not_pkg.as_deref(),
                a.change,
                a.stable_frame,
                a.ocr,
                a.timeout,
                a.interval,
            )?;
            emit_ok(as_json, "wait", res, "wait condition satisfied", Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Shot(a) => {
            let res = drv.shot(
                &a.out_path,
                a.max_dim,
                a.quality,
                a.raw,
                a.annotate,
                a.grid,
                a.grid_step,
                a.crop.as_deref(),
            )?;
            let msg = format!(
                "saved {} ({}x{})",
                a.out_path.display(),
                res["width"],
                res["height"]
            );
            emit_ok(as_json, "shot", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::FindImage {
            template_path,
            threshold,
            crop,
            scales,
            tap,
            ..
        } => {
            let sc = parse_scales(scales)?;
            let res = drv.find_image(template_path, *threshold, crop.as_deref(), &sc, *tap)?;
            let msg = if res["found"].as_bool() == Some(true) {
                format!(
                    "matched @{},{} score={:.3}",
                    res["x"],
                    res["y"],
                    res["score"].as_f64().unwrap_or(0.0)
                )
            } else {
                "template not found".to_string()
            };
            emit_ok(as_json, "find-image", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Pixel {
            coord,
            radius,
            expect,
            tolerance,
        } => {
            let img = drv.capture_image()?;
            let res = inspect_pixel_in_image(&img, coord, *radius, expect.as_deref(), *tolerance)?;
            let msg = format!(
                "pixel {},{} = {} rgb({})",
                res["x"],
                res["y"],
                res["hex"].as_str().unwrap_or(""),
                res["rgb"]
            );
            let matched = res["matched"].as_bool().unwrap_or(true);
            emit_ok(as_json, "pixel", res, &msg, Some(ser));
            Ok(if matched { EXIT_OK } else { EXIT_ERROR })
        }
        Commands::App { sub } => match sub {
            AppCmd::List { third_party } => {
                let apps = drv.app_list(*third_party)?;
                let text = apps.join("\n");
                emit_ok(
                    as_json,
                    "app.list",
                    json!({ "count": apps.len(), "apps": apps }),
                    &text,
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Launch { package } => {
                let _g = drv.store.lock(lock_to)?;
                let res = drv.app_launch(package)?;
                emit_ok(
                    as_json,
                    "app.launch",
                    res,
                    &format!("launched {package}"),
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Stop { package } => {
                let _g = drv.store.lock(lock_to)?;
                let res = drv.app_stop(package)?;
                emit_ok(
                    as_json,
                    "app.stop",
                    res,
                    &format!("stopped {package}"),
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Install { apk_path, .. } => {
                let _g = drv.store.lock(lock_to)?;
                let res = drv.app_install(apk_path)?;
                emit_ok(
                    as_json,
                    "app.install",
                    res,
                    &format!("installed {}", apk_path.display()),
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Uninstall { package } => {
                let _g = drv.store.lock(lock_to)?;
                let res = drv.app_uninstall(package)?;
                emit_ok(
                    as_json,
                    "app.uninstall",
                    res,
                    &format!("uninstalled {package}"),
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Current => {
                let st = drv.status()?;
                let cur = st["display"]["app_pkg"].as_str().unwrap_or("").to_string();
                emit_ok(
                    as_json,
                    "app.current",
                    json!({ "app_pkg": cur }),
                    &cur,
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Clear { .. } => Err(PhontrolError::device(
                "unsupported_on_ios",
                "Clearing app storage directly is not exposed on stock iOS.",
            )),
        },
        Commands::Open { uri, pkg, .. } => {
            let _g = drv.store.lock(lock_to)?;
            let res = drv.open_uri(uri, pkg.as_deref())?;
            emit_ok(as_json, "open", res, &format!("opened {uri}"), Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Clipboard { sub } => match sub {
            ClipboardCmd::Get => {
                let txt = drv.clipboard_get()?;
                emit_ok(
                    as_json,
                    "clipboard.get",
                    json!({ "text": txt }),
                    &sanitize_terminal_text(&txt, true),
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
            ClipboardCmd::Set { text } => {
                let _g = drv.store.lock(lock_to)?;
                drv.clipboard_set(text)?;
                emit_ok(
                    as_json,
                    "clipboard.set",
                    json!({ "len": text.chars().count() }),
                    "clipboard updated",
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Battery { sub } => match sub {
            BatteryCmd::Status => {
                let res = drv.battery()?;
                let text = format!(
                    "battery level={}% charging={}",
                    res["level"], res["charging"]
                );
                emit_ok(as_json, "battery.status", res, &text, Some(ser));
                Ok(EXIT_OK)
            }
            _ => Err(PhontrolError::device(
                "unsupported_on_ios",
                "Simulated battery overrides (`battery set/reset`) are Android-only.",
            )),
        },
        Commands::Net { sub } => match sub {
            NetCmd::Status => {
                let res = drv.net_status()?;
                let vpn_str = if res["vpn_active"].as_bool() == Some(true) {
                    if let Some(pkg) = res["vpn_pkg"]
                        .as_str()
                        .or_else(|| res["vpn_session"].as_str())
                        .or_else(|| res["vpn_interface"].as_str())
                    {
                        format!("on({pkg})")
                    } else {
                        "on".to_string()
                    }
                } else {
                    "off".to_string()
                };
                let msg = format!(
                    "platform={} ip={} vpn={vpn_str}",
                    res["platform"].as_str().unwrap_or("ios"),
                    res["wifi_ip"].as_str().unwrap_or("none")
                );
                emit_ok(as_json, "net.status", res, &msg, Some(ser));
                Ok(EXIT_OK)
            }
            _ => Err(PhontrolError::device(
                "unsupported_on_ios",
                "Simulated network toggles (`net wifi/data/offline/online/reset`) are Android-only; use `net status` on iOS.",
            )),
        },
        Commands::Shade { sub } => {
            let open = matches!(sub, ShadeCmd::Open);
            let _g = drv.store.lock(lock_to)?;
            let res = drv.shade(open)?;
            let label = if open { "shade.open" } else { "shade.close" };
            macro_record_step(&drv.store, json!({ "action": "shade", "open": open }))?;
            emit_ok(
                as_json,
                label,
                res,
                if open { "shade opened" } else { "shade closed" },
                Some(ser),
            );
            Ok(EXIT_OK)
        }
        Commands::Mirror(args) => {
            let MirrorArgs {
                bind,
                port,
                fps,
                max_dim,
                quality,
                grid,
                grid_step,
                interactive,
                allow_remote,
                duration,
            } = args.as_ref();
            let backend = crate::mirror::IosMirrorBackend::new(drv.clone());
            let res = crate::mirror::run_mirror_server_with_backend(
                backend,
                drv.store.clone(),
                MirrorConfig {
                    bind: bind.clone(),
                    port: *port,
                    fps: *fps,
                    max_dim: *max_dim,
                    quality: *quality,
                    grid: *grid,
                    grid_step: *grid_step,
                    interactive: *interactive,
                    allow_remote: *allow_remote,
                    duration_sec: *duration,
                    emit_ready_json: as_json,
                },
            )?;
            let msg = format!(
                "mirror stopped ({} frames in {}s)",
                res["frames_captured"], res["elapsed_sec"]
            );
            emit_ok(as_json, "mirror", res, &msg, Some(ser));
            Ok(EXIT_OK)
        }
        Commands::Push { local_path, .. } => {
            let _g = drv.store.lock(lock_to)?;
            let res = drv.push_media(local_path)?;
            emit_ok(
                as_json,
                "push",
                res,
                &format!("pushed {}", local_path.display()),
                Some(ser),
            );
            Ok(EXIT_OK)
        }
        Commands::State { sub } => match sub {
            StateCmd::Reset => {
                let _g = drv.store.lock(lock_to)?;
                let ep = drv.store.bump_epoch()?;
                emit_ok(
                    as_json,
                    "state.reset",
                    json!({ "epoch": ep }),
                    &format!("reset state epoch={ep}"),
                    Some(ser),
                );
                Ok(EXIT_OK)
            }
        },
        _ => Err(PhontrolError::device(
            "unsupported_on_ios",
            format!(
                "Command `{}` is Android-only (iOS does not expose this OS provider). Use `screen`, `tap`, `tap-text`, `find-text`, `scroll-to`, `assert`, `type`, `swipe`, `scroll`, `key`, `shade`, `wait`, `shot`, `mirror`, `find-image`, `pixel`, `app`, `open`, `clipboard`, `net status`, or `battery`.",
                command_label(&cli.command)
            ),
        )),
    }
}

fn dispatch(cli: &Cli) -> Result<i32> {
    let as_json = cli.as_json;
    let lock_to = cli.lock_timeout;
    let platform_filter = cli.platform.as_deref().and_then(DevicePlatform::parse);

    // Handle internal warm iOS daemon before any routing.
    if let Commands::IosDaemon { udid } = &cli.command {
        #[cfg(feature = "ios")]
        {
            let state_dir = resolve_state_dir(cli.state_dir.as_deref());
            crate::ios::daemon::run_ios_daemon(udid, &state_dir)?;
            return Ok(EXIT_OK);
        }
        #[cfg(not(feature = "ios"))]
        {
            let _ = udid;
            return Err(PhontrolError::device(
                "ios_disabled",
                "iOS support was disabled at compile time.",
            ));
        }
    }

    // For device-targeted commands, transparently route physical iPhones & booted Simulators
    // to IosDriver while preserving 100% of existing Android paths untouched.
    #[cfg(feature = "ios")]
    {
        let is_host_command = matches!(
            cli.command,
            Commands::Devices { .. }
                | Commands::Alias { .. }
                | Commands::Doctor { .. }
                | Commands::Skill { .. }
                | Commands::Ocr { .. }
                | Commands::DiffShot { .. }
                | Commands::Fleet { .. }
                | Commands::Mcp
                | Commands::IosDaemon { .. }
                | Commands::Macro {
                    sub: MacroCmd::Run { dry_run: true, .. }
                }
        );
        if !is_host_command {
            let state_dir = resolve_state_dir(cli.state_dir.as_deref());
            match resolve_target_device(cli.serial.as_deref(), platform_filter, &state_dir, 8.0) {
                Ok(TargetDevice::Ios(ios_drv)) => return dispatch_ios_command(cli, &ios_drv),
                Ok(TargetDevice::Android(_)) => {}
                Err(e)
                    if matches!(
                        platform_filter,
                        Some(DevicePlatform::Ios | DevicePlatform::IosSim)
                    ) || e.code == "device_ambiguous" =>
                {
                    return Err(e);
                }
                Err(_) => {}
            }
        }
    }

    match &cli.command {
        Commands::Devices { details } => {
            let state_dir = resolve_state_dir(cli.state_dir.as_deref());
            let res = list_all_devices_report(&state_dir, *details, 10.0, platform_filter)?;
            let lines: Vec<String> = res["devices"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|d| {
                            let ser =
                                sanitize_terminal_text(d["serial"].as_str().unwrap_or(""), false);
                            let st =
                                sanitize_terminal_text(d["state"].as_str().unwrap_or(""), false);
                            let plat = sanitize_terminal_text(
                                d["platform"].as_str().unwrap_or("android"),
                                false,
                            );
                            let plat_tag = format!(" [{plat}]");
                            let alias_str = d["aliases"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(Value::as_str)
                                        .map(|s| sanitize_terminal_text(s, false))
                                        .collect::<Vec<_>>()
                                        .join(",")
                                })
                                .filter(|s| !s.is_empty())
                                .map(|s| format!(" alias={s}"))
                                .unwrap_or_default();
                            let model =
                                sanitize_terminal_text(d["model"].as_str().unwrap_or(""), false);
                            let model_str = if model.is_empty() {
                                String::new()
                            } else {
                                format!(" model={model}")
                            };
                            if *details && st == "device" {
                                let hw = d["hardware_serial"]
                                    .as_str()
                                    .filter(|s| *s != d["serial"].as_str().unwrap_or(""))
                                    .map(|s| format!(" hw={}", sanitize_terminal_text(s, false)))
                                    .unwrap_or_default();
                                let ver = d["android_version"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(|s| {
                                        format!(" android={}", sanitize_terminal_text(s, false))
                                    })
                                    .or_else(|| {
                                        d["os_version"]
                                            .as_str()
                                            .filter(|s| !s.is_empty())
                                            .map(|s| {
                                                format!(" ios={}", sanitize_terminal_text(s, false))
                                            })
                                    })
                                    .unwrap_or_default();
                                let bat = d["battery_pct"]
                                    .as_i64()
                                    .map(|b| format!(" bat={b}%"))
                                    .unwrap_or_default();
                                let ts = d["tailscale_ip"]
                                    .as_str()
                                    .map(|ip| format!(" ts={ip}"))
                                    .unwrap_or_default();
                                let wifi = d["wifi_ip"]
                                    .as_str()
                                    .map(|ip| format!(" wifi={ip}"))
                                    .unwrap_or_default();
                                let dev_mode = if d["developer_mode"].as_bool() == Some(false) {
                                    " dev_mode=off"
                                } else {
                                    ""
                                };
                                format!(
                                    "{ser}\t{st}{plat_tag}{alias_str}{model_str}{hw}{ver}{bat}{wifi}{ts}{dev_mode}"
                                )
                            } else {
                                format!("{ser}\t{st}{plat_tag}{alias_str}{model_str}")
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            let text = if lines.is_empty() {
                "(no devices attached)".to_string()
            } else {
                lines.join("\n")
            };
            emit_ok(as_json, "devices", res, &text, None);
            Ok(EXIT_OK)
        }
        Commands::Alias { sub } => {
            let state_dir = resolve_state_dir(cli.state_dir.as_deref());
            match sub {
                AliasCmd::Set {
                    name,
                    serial,
                    allow_offline,
                } => {
                    let res = alias_set_multi(&state_dir, name, serial, *allow_offline, lock_to)?;
                    let safe_name = sanitize_terminal_text(name, false);
                    let safe_serial = sanitize_terminal_text(serial, false);
                    let hw_note = res["hardware_serial"]
                        .as_str()
                        .map(|h| format!(" (hw={})", sanitize_terminal_text(h, false)))
                        .unwrap_or_default();
                    let status_note = if res["online"].as_bool() == Some(true) {
                        "online"
                    } else {
                        "offline"
                    };
                    let msg =
                        format!("alias {safe_name} -> {safe_serial}{hw_note} [{status_note}]");
                    emit_ok(as_json, "alias.set", res, &msg, Some(serial));
                    Ok(EXIT_OK)
                }
                AliasCmd::List => {
                    let res = alias_list_multi(&state_dir)?;
                    let lines: Vec<String> = res["aliases"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|a| {
                                    let name = sanitize_terminal_text(
                                        a["alias"].as_str().unwrap_or(""),
                                        false,
                                    );
                                    let ser = sanitize_terminal_text(
                                        a["serial"].as_str().unwrap_or(""),
                                        false,
                                    );
                                    let st = match a["status"].as_str().unwrap_or("offline") {
                                        "online" => {
                                            let rser = sanitize_terminal_text(
                                                a["resolved_serial"].as_str().unwrap_or(&ser),
                                                false,
                                            );
                                            if rser != ser {
                                                format!("online via {rser}")
                                            } else {
                                                "online".to_string()
                                            }
                                        }
                                        "ambiguous" => {
                                            let cands = a["candidates"]
                                                .as_array()
                                                .map(|cs| {
                                                    cs.iter()
                                                        .filter_map(Value::as_str)
                                                        .map(|c| sanitize_terminal_text(c, false))
                                                        .collect::<Vec<_>>()
                                                        .join(", ")
                                                })
                                                .unwrap_or_default();
                                            format!("ambiguous: {cands}")
                                        }
                                        "unknown" => "unknown (adb unavailable)".to_string(),
                                        _ => "offline".to_string(),
                                    };
                                    let hw = a["hardware_serial"]
                                        .as_str()
                                        .map(|h| {
                                            format!(" hw={}", sanitize_terminal_text(h, false))
                                        })
                                        .unwrap_or_default();
                                    format!("{name}\t{ser}{hw}\t[{st}]")
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let text = if lines.is_empty() {
                        "(no aliases configured)".to_string()
                    } else {
                        lines.join("\n")
                    };
                    emit_ok(as_json, "alias.list", res, &text, None);
                    Ok(EXIT_OK)
                }
                AliasCmd::Remove { name } => {
                    let res = alias_remove(&state_dir, name, lock_to)?;
                    let msg = format!("removed alias {}", sanitize_terminal_text(name, false));
                    emit_ok(as_json, "alias.remove", res, &msg, None);
                    Ok(EXIT_OK)
                }
            }
        }
        Commands::Status => {
            let (adb, dev, _) = make_driver(cli, 10.0)?;
            let meta = adb.screen_meta(&dev.serial, 8.0)?;
            let text = format!(
                "device={} {}x{} rot={} app={} awake={} locked={}",
                dev.serial,
                meta.width,
                meta.height,
                meta.rotation,
                meta.app_pkg,
                meta.awake,
                meta.locked
            );
            emit_ok(
                as_json,
                "status",
                json!({ "device": dev, "display": meta }),
                &text,
                Some(&dev.serial),
            );
            Ok(EXIT_OK)
        }
        Commands::Doctor { strict } => {
            let state_dir = resolve_state_dir(cli.state_dir.as_deref());
            let report = run_doctor_with_state_dir(cli.serial.as_deref(), &state_dir);
            let mut lines = Vec::new();
            if let Some(arr) = report["checks"].as_array() {
                for c in arr {
                    let st = sanitize_terminal_text(c["status"].as_str().unwrap_or("?"), false)
                        .to_uppercase();
                    lines.push(format!(
                        "[{st}] {}: {}",
                        sanitize_terminal_text(c["name"].as_str().unwrap_or(""), false),
                        sanitize_terminal_text(c["detail"].as_str().unwrap_or(""), false)
                    ));
                }
            }
            let ok = if *strict {
                report["strict_healthy"].as_bool().unwrap_or(false)
            } else {
                report["healthy"].as_bool().unwrap_or(false)
            };
            emit_ok(as_json, "doctor", report, &lines.join("\n"), None);
            Ok(if ok { EXIT_OK } else { EXIT_ERROR })
        }
        Commands::Setup { apk } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            let res = setup_device_helper(&adb, &dev.serial, apk.as_deref())?;
            let text = format!(
                "setup ok apk={} u2_server={} ime={}",
                res["remote_apk"].as_str().unwrap_or(""),
                res["u2_server_running"],
                res["ime_id"].as_str().unwrap_or("")
            );
            emit_ok(as_json, "setup", res, &text, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Skill { sub } => match sub {
            SkillCmd::Print => {
                if as_json {
                    emit_ok(
                        as_json,
                        "skill.print",
                        json!({ "content": BUNDLED_SKILL_MD }),
                        "",
                        None,
                    );
                } else {
                    print!("{BUNDLED_SKILL_MD}");
                }
                Ok(EXIT_OK)
            }
            SkillCmd::Install { target, force } => {
                let res = install_skill(target, *force, None)?;
                let paths: Vec<&str> = res["installed"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                emit_ok(
                    as_json,
                    "skill.install",
                    res.clone(),
                    &format!("installed SKILL.md -> {}", paths.join(", ")),
                    None,
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Screen(args) => {
            let ScreenArgs {
                diff,
                session,
                ocr,
                ocr_auto,
                max_elements,
                all,
                interactive,
                strict_capture,
                shot,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let ocr_mode = if *ocr {
                "on"
            } else if *ocr_auto {
                "auto"
            } else {
                "off"
            };
            let res = drv.capture_screen_with_options(
                *diff,
                session,
                ocr_mode,
                if *all { None } else { Some(*max_elements) },
                Some(80),
                *strict_capture,
                shot.as_deref(),
                *interactive,
            )?;
            let rendered = res["rendered"].as_str().unwrap_or("").to_string();
            emit_ok(as_json, "screen", res, &rendered, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Tap {
            target,
            long_ms,
            double,
            no_verify,
            strict_bounds,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let mut res = drv.tap(target, *long_ms, *double, !no_verify, *strict_bounds)?;
            let mut step = json!({ "action": "tap", "target": target });
            if let Some(ms) = long_ms {
                step["long_ms"] = json!(ms);
            }
            if *double {
                step["double"] = json!(true);
            }
            if *no_verify {
                step["verify"] = json!(false);
            }
            if *strict_bounds {
                step["strict_bounds"] = json!(true);
            }
            macro_record_step(&store, step)?;
            let mut msg = format!("tapped {target} @{},{}", res["x"], res["y"]);
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "tap", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Hold {
            target,
            duration_ms,
            no_verify,
            strict_bounds,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let mut res = drv.hold(target, *duration_ms, !no_verify, *strict_bounds)?;
            let mut step = json!({ "action": "hold", "target": target, "ms": duration_ms });
            if *no_verify {
                step["verify"] = json!(false);
            }
            if *strict_bounds {
                step["strict_bounds"] = json!(true);
            }
            macro_record_step(&store, step)?;
            let mut msg = format!("held {target} @{},{} ({duration_ms}ms)", res["x"], res["y"]);
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "hold", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::TapText(args) => {
            let TapTextArgs {
                query,
                exact,
                ocr,
                ocr_fallback,
                index,
                long_ms,
                double,
                after,
                after_ms,
                session,
            } = args.as_ref();
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let ocr_mode = if *ocr {
                "on"
            } else if *ocr_fallback {
                "fallback"
            } else {
                "off"
            };
            let _g = store.lock(lock_to)?;
            let mut res = drv.tap_text(query, *exact, ocr_mode, *index, *long_ms, *double)?;
            let mut step = json!({ "action": "tap_text", "query": query });
            if *exact {
                step["exact"] = json!(true);
            }
            if *ocr {
                step["ocr"] = json!(true);
            }
            if *ocr_fallback {
                step["ocr_fallback"] = json!(true);
            }
            if let Some(i) = index {
                step["index"] = json!(i);
            }
            if let Some(ms) = long_ms {
                step["long_ms"] = json!(ms);
            }
            if *double {
                step["double"] = json!(true);
            }
            macro_record_step(&store, step)?;
            let mut msg = format!(
                "tapped ({}) {:?} @{},{}",
                res["source"].as_str().unwrap_or(""),
                res["matched_label"].as_str().unwrap_or(""),
                res["x"],
                res["y"]
            );
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "tap-text", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::FindText {
            query,
            exact,
            ocr,
            ocr_fallback,
            max_matches,
        } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let ocr_mode = if *ocr {
                "on"
            } else if *ocr_fallback {
                "fallback"
            } else {
                "off"
            };
            let res = drv.find_text_limited(query, *exact, ocr_mode, *max_matches)?;
            let mut lines = Vec::new();
            if let Some(arr) = res["matches"].as_array() {
                for m in arr {
                    let r = m["ref"]
                        .as_str()
                        .map(|s| format!("[{s}] "))
                        .unwrap_or_default();
                    let role = sanitize_terminal_text(m["role"].as_str().unwrap_or(""), false);
                    let lbl = sanitize_terminal_text(m["label"].as_str().unwrap_or(""), false);
                    lines.push(format!("{r}{role} {lbl:?} @{},{}", m["x"], m["y"]));
                }
            }
            if res["truncated"].as_bool() == Some(true) {
                lines.push(format!(
                    "... truncated ({} of {} matches; pass --max-matches to increase)",
                    res["count"], res["total_matches"]
                ));
            }
            let text = if lines.is_empty() {
                format!("(0 matches for {query:?})")
            } else {
                lines.join("\n")
            };
            emit_ok(as_json, "find-text", res, &text, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::ScrollTo(args) => {
            let ScrollToArgs {
                query,
                direction,
                max_scrolls,
                distance,
                exact,
                ocr,
                tap,
                after,
                after_ms,
                session,
            } = args.as_ref();
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let mut res = drv.scroll_to(
                query,
                direction,
                *max_scrolls,
                *distance,
                *exact,
                *ocr,
                *tap,
            )?;
            let mut step = json!({
                "action": "scroll_to",
                "query": query,
                "direction": direction,
                "max_scrolls": max_scrolls,
                "distance": distance,
            });
            if *exact {
                step["exact"] = json!(true);
            }
            if *ocr {
                step["ocr"] = json!(true);
            }
            if *tap {
                step["tap"] = json!(true);
            }
            let ref_note = res["ref"]
                .as_str()
                .map(|r| format!("[{r}] "))
                .unwrap_or_default();
            let tapped_note = if res["tapped"].as_bool() == Some(true) {
                " (tapped)"
            } else {
                ""
            };
            let mut msg = format!(
                "found {ref_note}{:?} @{},{} after {} scroll(s){tapped_note}",
                sanitize_terminal_text(res["matched_label"].as_str().unwrap_or(""), false),
                res["x"],
                res["y"],
                res["scrolls"]
            );
            // Never hide a completed scroll/tap action if macro journal append fails (High #2)!
            if let Err(rec_err) = macro_record_step(&store, step) {
                res["action_completed"] = json!(true);
                res["recording_error"] = json!({
                    "code": rec_err.code,
                    "message": rec_err.message,
                });
                msg.push_str(&format!(
                    "\n[macro recording failed (action completed — do not retry blindly): {} ({})]",
                    rec_err.code,
                    sanitize_terminal_text(&rec_err.message, false)
                ));
            }
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "scroll-to", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Assert(args) => {
            let AssertArgs {
                text,
                gone,
                pkg,
                not_pkg,
                unlocked,
                ocr,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            // Acquire device lock before observing/recording so macro steps stay ordered (Medium #1).
            let _g = store.lock(lock_to)?;
            let res = drv.assert_state(
                text,
                gone,
                pkg.as_deref(),
                not_pkg.as_deref(),
                *unlocked,
                *ocr,
            )?;
            if res["passed"].as_bool() != Some(true) {
                let reasons: Vec<String> = res["failed_checks"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(|s| sanitize_terminal_text(s, false))
                            .collect()
                    })
                    .unwrap_or_default();
                return Err(PhontrolError::validation(
                    "assertion_failed",
                    format!("Assertion failed: {}", reasons.join("; ")),
                )
                .with_data(res));
            }
            // Only record passing assertions in macro journals (Medium #1).
            let mut step = json!({ "action": "assert" });
            if !text.is_empty() {
                step["text"] = json!(text);
            }
            if !gone.is_empty() {
                step["gone"] = json!(gone);
            }
            if let Some(p) = pkg {
                step["pkg"] = json!(p);
            }
            if let Some(np) = not_pkg {
                step["not_pkg"] = json!(np);
            }
            if *unlocked {
                step["unlocked"] = json!(true);
            }
            if *ocr {
                step["ocr"] = json!(true);
            }
            macro_record_step(&store, step)?;
            let cnt = res["checks"].as_array().map(Vec::len).unwrap_or(0);
            let msg = format!(
                "assert ok ({cnt} check(s), app={})",
                sanitize_terminal_text(res["app_pkg"].as_str().unwrap_or(""), false)
            );
            emit_ok(as_json, "assert", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Fill(args) => {
            let FillArgs {
                fields,
                submit,
                clear,
                allow_ascii_fallback,
                after,
                after_ms,
                session,
            } = args.as_ref();
            validate_after_ms(*after, *after_ms)?;
            let parsed_fields: Vec<(String, String)> = fields
                .iter()
                .enumerate()
                .map(|(i, spec)| parse_field_assignment_at(spec, i + 1))
                .collect::<Result<Vec<_>>>()?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            if store.load_macro().is_some() {
                return Err(PhontrolError::validation(
                    "macro_fill_unsupported",
                    "Cannot run `fill` while macro recording is active (prevents omitting steps or writing sensitive form values into macro JSON); stop recording first or use explicit `type` steps.",
                ));
            }
            let mut res = drv.fill_form(
                &parsed_fields,
                submit.as_deref(),
                *clear,
                *allow_ascii_fallback,
            )?;
            let mut msg = if let Some(sub) = res["submitted"]["matched_label"].as_str() {
                format!(
                    "filled {} field(s) and tapped {:?}",
                    res["filled_count"],
                    sanitize_terminal_text(sub, false)
                )
            } else {
                format!("filled {} field(s)", res["filled_count"])
            };
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "fill", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::FindImage {
            template_path,
            threshold,
            crop,
            scales,
            tap,
            long_ms,
        } => {
            let parsed_scales = parse_scales(scales)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let res = drv.find_image(
                template_path,
                *threshold,
                crop.as_deref(),
                &parsed_scales,
                *tap,
                *long_ms,
            )?;
            let abs_tpl = template_path
                .canonicalize()
                .unwrap_or_else(|_| template_path.clone());
            let mut step = json!({
                "action": "find_image",
                "template": abs_tpl.to_string_lossy(),
                "threshold": threshold,
            });
            if let Some(c) = crop {
                step["crop"] = json!(c);
            }
            if scales != "1.0" {
                step["scales"] = json!(scales);
            }
            if *tap {
                step["tap"] = json!(true);
            }
            if let Some(ms) = long_ms {
                step["long_ms"] = json!(ms);
            }
            macro_record_step(&store, step)?;

            if res["found"].as_bool() != Some(true) {
                let name = template_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("template");
                return Err(PhontrolError::new(
                    "image_not_found",
                    format!(
                        "Template {name} not found (best score={} < {threshold}).",
                        res["score"]
                    ),
                )
                .with_data(res));
            }
            let name = template_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("template");
            let tapped_note = if res["tapped"].as_bool() == Some(true) {
                " (tapped)"
            } else {
                ""
            };
            let msg = format!(
                "found {name} score={} @{},{}{tapped_note}",
                res["score"], res["center"][0], res["center"][1]
            );
            emit_ok(as_json, "find-image", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::ReadList {
            direction,
            max_screens,
            max_items,
            distance,
        } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let res = drv.read_list(direction, *max_screens, *max_items, *distance)?;
            let mut lines = vec![format!(
                "read-list count={} screens={} stop={}",
                res["count"],
                res["screens_read"],
                res["stop_reason"].as_str().unwrap_or("")
            )];
            if let Some(items) = res["items"].as_array() {
                for it in items {
                    lines.push(format!(
                        "{} {:?} @{},{}",
                        it["role"].as_str().unwrap_or(""),
                        it["label"].as_str().unwrap_or(""),
                        it["x"],
                        it["y"]
                    ));
                }
            }
            emit_ok(
                as_json,
                "read-list",
                res,
                &lines.join("\n"),
                Some(&dev.serial),
            );
            Ok(EXIT_OK)
        }
        Commands::Batch {
            source,
            continue_on_error,
        } => {
            let raw = if source == "-" {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s).map_err(|e| {
                    PhontrolError::new("io_error", format!("Failed reading stdin: {e}"))
                })?;
                s
            } else {
                std::fs::read_to_string(source).map_err(|e| {
                    PhontrolError::validation(
                        "file_not_found",
                        format!("Failed to read batch file {source:?}: {e}"),
                    )
                })?
            };
            let steps = parse_batch_document(&raw)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let (report, exit_code) = execute_batch(&drv, &steps, *continue_on_error);
            if exit_code != 0 {
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string(&json!({
                            "ok": false,
                            "command": "batch",
                            "device": dev.serial,
                            "data": report,
                            "error": {
                                "code": "batch_failed",
                                "message": format!("Batch had {} failed step(s) out of {}.", report["failed"], report["executed"]),
                            },
                        }))
                        .unwrap()
                    );
                } else {
                    eprintln!(
                        "batch failed ({}/{} steps failed)",
                        report["failed"], report["executed"]
                    );
                }
                return Ok(exit_code);
            }
            let msg = format!(
                "batch ok ({}/{} steps)",
                report["executed"], report["total"]
            );
            emit_ok(as_json, "batch", report, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Macro { sub } => match sub {
            MacroCmd::Start {
                out_path,
                overwrite,
            } => {
                let (_, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = macro_start(&store, out_path, *overwrite)?;
                let msg = format!(
                    "recording macro -> {}",
                    res["output_path"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "macro.start", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            MacroCmd::Status => {
                let (_, dev, store) = make_driver(cli, 10.0)?;
                let res = macro_status(&store);
                let msg = if res["active"].as_bool() == Some(true) {
                    format!(
                        "recording -> {} ({} steps)",
                        res["output_path"].as_str().unwrap_or(""),
                        res["step_count"]
                    )
                } else {
                    "inactive".to_string()
                };
                emit_ok(as_json, "macro.status", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            MacroCmd::Stop {
                discard,
                overwrite,
                allow_truncated,
            } => {
                let (_, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = macro_stop(&store, *discard, *overwrite, *allow_truncated)?;
                let msg = if *discard {
                    format!("discarded macro ({} steps)", res["step_count"])
                } else {
                    format!(
                        "saved macro {} ({} steps)",
                        res["output_path"].as_str().unwrap_or(""),
                        res["step_count"]
                    )
                };
                emit_ok(as_json, "macro.stop", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            MacroCmd::Run {
                path,
                dry_run,
                continue_on_error,
            } => {
                if *dry_run {
                    let (report, _) = macro_run(None, path, true, false)?;
                    let msg = format!(
                        "dry-run ok: {} steps in {}",
                        report["step_count"],
                        report["path"].as_str().unwrap_or("")
                    );
                    emit_ok(as_json, "macro.run", report, &msg, None);
                    return Ok(EXIT_OK);
                }
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let (report, code) = macro_run(Some(&drv), path, false, *continue_on_error)?;
                if code != 0 {
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "ok": false,
                                "command": "macro.run",
                                "device": dev.serial,
                                "data": report,
                                "error": {
                                    "code": "macro_failed",
                                    "message": format!("Macro had {} failed step(s) out of {}.", report["failed"], report["executed"]),
                                },
                            }))
                            .unwrap()
                        );
                    } else {
                        eprintln!(
                            "macro failed ({}/{} steps failed)",
                            report["failed"], report["executed"]
                        );
                    }
                    return Ok(code);
                }
                let msg = format!(
                    "macro ok ({}/{} steps)",
                    report["executed"], report["total"]
                );
                emit_ok(as_json, "macro.run", report, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Swipe {
            start,
            end,
            duration_ms,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let mut res = drv.swipe(start, end, *duration_ms)?;
            macro_record_step(
                &store,
                json!({ "action": "swipe", "start": start, "end": end, "ms": duration_ms }),
            )?;
            let mut msg = format!("swiped {start} -> {end} ({duration_ms}ms)");
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "swipe", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Drag {
            start,
            end,
            duration_ms,
        } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let res = drv.swipe(start, end, *duration_ms)?;
            macro_record_step(
                &store,
                json!({ "action": "drag", "start": start, "end": end, "ms": duration_ms }),
            )?;
            emit_ok(
                as_json,
                "drag",
                res,
                &format!("dragged {start} -> {end} ({duration_ms}ms)"),
                Some(&dev.serial),
            );
            Ok(EXIT_OK)
        }
        Commands::Scroll {
            direction,
            distance,
            duration_ms,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let mut res = drv.scroll(direction, *distance, *duration_ms)?;
            macro_record_step(
                &store,
                json!({ "action": "scroll", "direction": direction, "distance": distance, "ms": duration_ms }),
            )?;
            let mut msg = format!("scrolled {direction}");
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "scroll", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Type {
            text,
            ref_str,
            clear,
            enter,
            no_verify,
            allow_ascii_fallback,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let mut res = drv.type_text(
                text,
                ref_str.as_deref(),
                *clear,
                *enter,
                !no_verify,
                *allow_ascii_fallback,
            )?;
            let mut step = json!({ "action": "type", "text": text });
            if let Some(r) = ref_str {
                step["ref"] = json!(r);
            }
            if *clear {
                step["clear"] = json!(true);
            }
            if *enter {
                step["enter"] = json!(true);
            }
            if *no_verify {
                step["verify"] = json!(false);
            }
            if *allow_ascii_fallback {
                step["allow_ascii_fallback"] = json!(true);
            }
            macro_record_step(&store, step)?;
            let mut msg = format!(
                "typed {} chars ({})",
                res["chars"],
                res["method"].as_str().unwrap_or("")
            );
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "type", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Key {
            key_name,
            after,
            after_ms,
            session,
        } => {
            validate_after_ms(*after, *after_ms)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let mut res = drv.press_key(key_name)?;
            macro_record_step(&store, json!({ "action": "key", "key": key_name }))?;
            let mut msg = format!("pressed {}", res["keycode"].as_str().unwrap_or(""));
            maybe_attach_after(&drv, &mut res, &mut msg, *after, *after_ms, session)?;
            emit_ok(as_json, "key", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Open { uri, mime, pkg } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            let out = adb.open_uri(&dev.serial, uri, mime.as_deref(), pkg.as_deref(), 15.0)?;
            let mut step = json!({ "action": "open", "uri": uri });
            if let Some(m) = mime {
                step["mime"] = json!(m);
            }
            if let Some(p) = pkg {
                step["pkg"] = json!(p);
            }
            macro_record_step(&store, step)?;
            emit_ok(
                as_json,
                "open",
                json!({ "uri": uri, "mime": mime, "pkg": pkg, "output": out }),
                &format!("opened {uri}"),
                Some(&dev.serial),
            );
            Ok(EXIT_OK)
        }
        Commands::Share(args) => {
            let ShareArgs {
                file_path,
                to_pkg,
                component,
                text,
                mime,
                remote,
                no_overwrite,
                index_timeout,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            let res = share_content_with_component(
                &adb,
                &dev.serial,
                file_path.as_deref(),
                text.as_deref(),
                to_pkg.as_deref(),
                component.as_deref(),
                mime.as_deref(),
                remote.as_deref(),
                !no_overwrite,
                *index_timeout,
                15.0,
            )?;
            let mut step = json!({ "action": "share" });
            if let Some(fp) = file_path {
                let abs = fp.canonicalize().unwrap_or_else(|_| fp.clone());
                step["file"] = json!(abs.to_string_lossy());
            }
            if let Some(t) = text {
                step["text"] = json!(t);
            }
            if let Some(p) = to_pkg {
                step["to"] = json!(p);
            }
            if let Some(c) = component {
                step["component"] = json!(c);
            }
            if let Some(m) = mime {
                step["mime"] = json!(m);
            }
            if let Some(r) = remote {
                step["remote"] = json!(r);
            }
            if *no_overwrite {
                step["overwrite"] = json!(false);
            }
            macro_record_step(&store, step)?;
            let to_note = to_pkg
                .as_ref()
                .map(|p| format!(" to {p}"))
                .unwrap_or_default();
            let uri_note = res["media_uri"]
                .as_str()
                .map(|u| format!(" ({u})"))
                .unwrap_or_default();
            let msg = format!(
                "shared {}{to_note}{uri_note}",
                res["mime"].as_str().unwrap_or("")
            );
            emit_ok(as_json, "share", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Popup { sub } => match sub {
            PopupCmd::Dismiss {
                policy,
                max_dialogs,
                dry_run,
            } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = dismiss_popups(&drv, policy, *max_dialogs, *dry_run, 0.45)?;
                if !dry_run {
                    macro_record_step(
                        &store,
                        json!({ "action": "popup_dismiss", "policy": policy, "max": max_dialogs }),
                    )?;
                }
                let cnt = res["dismissed_count"].as_u64().unwrap_or(0);
                let msg = if cnt == 0 {
                    "no matching popup".to_string()
                } else {
                    let parts: Vec<String> = res["actions"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|a| {
                                    format!(
                                        "{:?} ({}) @{},{}",
                                        a["label"].as_str().unwrap_or(""),
                                        a["reason"].as_str().unwrap_or(""),
                                        a["x"],
                                        a["y"]
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let pref = if *dry_run {
                        "would dismiss"
                    } else {
                        "dismissed"
                    };
                    format!("{pref} {cnt}: {}", parts.join("; "))
                };
                emit_ok(as_json, "popup.dismiss", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Otp {
            sender_filter,
            pkg_filter,
            timeout,
            interval,
            since_now,
            min_digits,
            max_digits,
        } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            let res = wait_for_otp(
                &adb,
                &dev.serial,
                sender_filter.as_deref(),
                pkg_filter.as_deref(),
                *timeout,
                *interval,
                *since_now,
                *min_digits,
                *max_digits,
            )?;
            let code = res["code"].as_str().unwrap_or("").to_string();
            emit_ok(as_json, "otp", res, &code, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Wait(args) => {
            let WaitArgs {
                text,
                any_text,
                gone,
                pkg,
                not_pkg,
                settle,
                stable_frame,
                change,
                crop,
                ocr,
                allow_blank,
                samples,
                threshold,
                interval,
                timeout,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, timeout.min(10.0))?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to.min(*timeout))?;
            let res = drv.wait_for_extended(
                text.as_deref(),
                any_text,
                gone.as_deref(),
                pkg.as_deref(),
                not_pkg.as_deref(),
                *settle,
                *stable_frame,
                *change,
                crop.as_deref(),
                *ocr,
                *allow_blank,
                *samples,
                *threshold,
                *interval,
                *timeout,
            )?;
            let mut step = json!({
                "action": "wait",
                "timeout": timeout,
                "samples": samples,
                "threshold": threshold,
                "interval": interval,
            });
            if let Some(t) = text {
                step["text"] = json!(t);
            }
            if !any_text.is_empty() {
                step["any_text"] = json!(any_text);
            }
            if let Some(g) = gone {
                step["gone"] = json!(g);
            }
            if let Some(p) = pkg {
                step["pkg"] = json!(p);
            }
            if let Some(np) = not_pkg {
                step["not_pkg"] = json!(np);
            }
            if *settle {
                step["settle"] = json!(true);
            }
            if *stable_frame {
                step["stable_frame"] = json!(true);
            }
            if *change {
                step["change"] = json!(true);
            }
            if let Some(c) = crop {
                step["crop"] = json!(c);
            }
            if *ocr {
                step["ocr"] = json!(true);
            }
            if *allow_blank {
                step["allow_blank"] = json!(true);
            }
            macro_record_step(&store, step)?;
            let matched_note = res["matched_text"]
                .as_str()
                .map(|m| format!(" text={:?}", sanitize_terminal_text(m, false)))
                .unwrap_or_default();
            let msg = format!(
                "matched in {}s (app={}){matched_note}",
                res["elapsed_sec"],
                sanitize_terminal_text(res["app_pkg"].as_str().unwrap_or(""), false)
            );
            emit_ok(as_json, "wait", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Shot(args) => {
            let ShotArgs {
                out_path,
                max_dim,
                quality,
                raw,
                annotate,
                ocr,
                grid,
                grid_step,
                crop,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let res = drv.capture_shot(
                out_path,
                *max_dim,
                *quality,
                *raw,
                *annotate,
                *ocr,
                *grid,
                *grid_step,
                crop.as_deref(),
            )?;
            let blank_note = if res.is_blank_frame {
                " blank_frame=true"
            } else {
                ""
            };
            let ann_note = res
                .annotations
                .as_ref()
                .map(|a| format!(" annotations={}", a.len()))
                .unwrap_or_default();
            let grid_note = if res.grid { " grid=true" } else { "" };
            let msg = format!(
                "saved {} device_size={}x{} image_size={}x{} scale={:.4}{}{}{}",
                res.path.display(),
                res.device_width,
                res.device_height,
                res.image_width,
                res.image_height,
                res.scale,
                ann_note,
                grid_note,
                blank_note
            );
            emit_ok(as_json, "shot", res.to_json(), &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Ocr { image_path } => {
            let (boxes, backend) = run_ocr_with_backend(image_path, 15.0)?;
            let data = json!({
                "image": image_path.to_string_lossy(),
                "backend": backend,
                "count": boxes.len(),
                "boxes": boxes.iter().map(|b| b.to_json()).collect::<Vec<_>>(),
            });
            let text = if boxes.is_empty() {
                "(no text detected)".to_string()
            } else {
                boxes
                    .iter()
                    .map(|b| {
                        let qt = serde_json::to_string(&b.text)
                            .unwrap_or_else(|_| format!("{:?}", b.text));
                        format!("ocr {qt} @{},{}", b.cx, b.cy)
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            emit_ok(as_json, "ocr", data, &text, None);
            Ok(EXIT_OK)
        }
        Commands::Push {
            local_path,
            remote_path,
            gallery,
            overwrite,
            index_timeout,
        } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            let res = push_media(
                &adb,
                &dev.serial,
                local_path,
                remote_path.as_deref(),
                *gallery,
                *overwrite,
                *index_timeout,
            )?;
            let uri_note = res["media_uri"]
                .as_str()
                .map(|u| format!(" media_uri={u}"))
                .unwrap_or_default();
            let msg = format!(
                "pushed {} -> {} ({} bytes){uri_note}",
                res["local_path"].as_str().unwrap_or(""),
                res["remote_path"].as_str().unwrap_or(""),
                res["bytes"]
            );
            emit_ok(as_json, "push", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Pull {
            remote_path,
            local_path,
        } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            adb.pull_file(&dev.serial, remote_path, local_path, 60.0)?;
            let bytes = std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);
            let msg = format!(
                "pulled {remote_path} -> {} ({bytes} bytes)",
                local_path.display()
            );
            emit_ok(
                as_json,
                "pull",
                json!({ "remote_path": remote_path, "local_path": local_path.to_string_lossy(), "bytes": bytes }),
                &msg,
                Some(&dev.serial),
            );
            Ok(EXIT_OK)
        }
        Commands::App { sub } => match sub {
            AppCmd::Install {
                apk_path,
                no_replace,
                no_grant,
            } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.app_install(apk_path, !no_replace, !no_grant)?;
                let msg = format!(
                    "installed {}: {}",
                    apk_path.display(),
                    res["output"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "app.install", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            AppCmd::Uninstall { package } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.app_uninstall(package)?;
                let msg = format!(
                    "uninstalled {package}: {}",
                    res["output"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "app.uninstall", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            AppCmd::Launch { package } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.app_launch(package)?;
                macro_record_step(
                    &store,
                    json!({ "action": "app_launch", "package": package }),
                )?;
                emit_ok(
                    as_json,
                    "app.launch",
                    res,
                    &format!("launched {package}"),
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Stop { package } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.app_stop(package)?;
                macro_record_step(&store, json!({ "action": "app_stop", "package": package }))?;
                emit_ok(
                    as_json,
                    "app.stop",
                    res,
                    &format!("stopped {package}"),
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Clear { package } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.app_clear(package)?;
                let msg = format!(
                    "cleared {package}: {}",
                    res["output"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "app.clear", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            AppCmd::List { third_party } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store);
                let pkgs = drv.app_list(*third_party)?;
                let text = pkgs.join("\n");
                emit_ok(
                    as_json,
                    "app.list",
                    json!({ "count": pkgs.len(), "packages": pkgs }),
                    &text,
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
            AppCmd::Current => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let meta = adb.screen_meta(&dev.serial, 8.0)?;
                let text = format!("{} ({})", meta.app_pkg, meta.focus_window);
                emit_ok(
                    as_json,
                    "app.current",
                    json!({ "app_pkg": meta.app_pkg, "focus_window": meta.focus_window }),
                    &text,
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Notifications {
            max_items,
            pkg_filter,
            redact,
        } => {
            let (adb, dev, _) = make_driver(cli, 10.0)?;
            let res = fetch_notifications(
                &adb,
                &dev.serial,
                *max_items,
                pkg_filter.as_deref(),
                *redact,
                12.0,
            )?;
            let mut lines = Vec::new();
            if let Some(arr) = res["notifications"].as_array() {
                for n in arr {
                    let mut parts = vec![n["package"].as_str().unwrap_or("").to_string()];
                    if let Some(t) = n["title"].as_str()
                        && !t.is_empty()
                    {
                        parts.push(format!("{t:?}"));
                    }
                    if let Some(t) = n["text"].as_str()
                        && !t.is_empty()
                    {
                        parts.push(format!("{t:?}"));
                    }
                    lines.push(parts.join(" "));
                }
            }
            let text = if lines.is_empty() {
                "(no active notifications)".to_string()
            } else {
                lines.join("\n")
            };
            emit_ok(as_json, "notifications", res, &text, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Digest(args) => {
            let DigestArgs {
                since_last,
                cursor,
                peek,
                reset,
                pkg,
                redact,
                max_items,
                no_sms,
                follow,
                interval,
                duration,
                out,
            } = args.as_ref();
            if out.is_some() && !*follow {
                return Err(PhontrolError::validation(
                    "out_requires_follow",
                    "`--out` is only supported together with `--follow` (for a single snapshot use `--json`).",
                ));
            }
            if *follow && *peek {
                return Err(PhontrolError::validation(
                    "conflicting_flags",
                    "Cannot combine `--follow` with `--peek`; follow mode must advance its cursor.",
                ));
            }
            let pkg_filters = parse_pkg_filters(pkg.as_deref())?;
            let opts = DigestOptions {
                since_last: *since_last,
                cursor: cursor.clone(),
                peek: *peek,
                reset: *reset,
                pkg_filters,
                redact: *redact,
                max_items: *max_items,
                include_sms: !*no_sms,
            };
            validate_digest_options(&opts)?;
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            if *follow {
                let summary = run_digest_follow(
                    &adb,
                    &dev.serial,
                    &store,
                    &opts,
                    *interval,
                    *duration,
                    out.as_deref(),
                    as_json,
                    lock_to,
                )?;
                if !as_json {
                    println!(
                        "digest follow stopped: polls={} failed={} events={} elapsed={}s",
                        summary["polls"],
                        summary["failed_polls"],
                        summary["events_emitted"],
                        summary["elapsed_sec"]
                    );
                }
                Ok(EXIT_OK)
            } else {
                let res = run_digest(&adb, &dev.serial, &store, &opts, lock_to)?;
                let text = format_digest_text(&res);
                emit_ok(as_json, "digest", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        }
        Commands::Clipboard { sub } => match sub {
            ClipboardCmd::Get => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.clipboard_get()?;
                let t = res["text"].as_str().unwrap_or("").to_string();
                emit_ok(as_json, "clipboard.get", res, &t, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            ClipboardCmd::Set { text } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.clipboard_set(text)?;
                let msg = format!("clipboard set ({} chars)", res["chars"]);
                emit_ok(as_json, "clipboard.set", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Rotate { mode } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let res = drv.rotate(mode)?;
            let msg = format!("rotation={}", res["mode"].as_str().unwrap_or(""));
            emit_ok(as_json, "rotate", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Theme { mode } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let res = drv.set_theme(mode)?;
            let msg = format!(
                "theme={} ({})",
                res["theme"].as_str().unwrap_or(""),
                res["readback"].as_str().unwrap_or("")
            );
            emit_ok(as_json, "theme", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Net { sub } => match sub {
            NetCmd::Status => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = net_status(&adb, &dev.serial, 8.0)?;
                let vpn_str = if res["vpn_active"].as_bool() == Some(true) {
                    if let Some(pkg) = res["vpn_pkg"]
                        .as_str()
                        .or_else(|| res["vpn_interface"].as_str())
                    {
                        if let Some(region) = res["vpn_region"].as_str() {
                            format!("on({pkg} · {region})")
                        } else {
                            format!("on({pkg})")
                        }
                    } else {
                        "on".to_string()
                    }
                } else {
                    "off".to_string()
                };
                let msg = format!(
                    "wifi={} data={} airplane={} ip={} vpn={vpn_str}",
                    if res["wifi_enabled"].as_bool() == Some(true) {
                        "on"
                    } else {
                        "off"
                    },
                    if res["mobile_data_enabled"].as_bool() == Some(true) {
                        "on"
                    } else {
                        "off"
                    },
                    if res["airplane_mode"].as_bool() == Some(true) {
                        "on"
                    } else {
                        "off"
                    },
                    res["wifi_ip"].as_str().unwrap_or("none")
                );
                emit_ok(as_json, "net.status", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            NetCmd::Wifi { state, force } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let mode = format!("wifi-{state}");
                let _g = store.lock(lock_to)?;
                let res = net_set(&adb, &dev.serial, &mode, *force, 10.0)?;
                macro_record_step(
                    &store,
                    json!({ "action": "net", "mode": mode, "force": force }),
                )?;
                emit_ok(
                    as_json,
                    "net.wifi",
                    res,
                    &format!("net {mode}"),
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
            NetCmd::Data { state } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let mode = format!("data-{state}");
                let _g = store.lock(lock_to)?;
                let res = net_set(&adb, &dev.serial, &mode, false, 10.0)?;
                macro_record_step(&store, json!({ "action": "net", "mode": mode }))?;
                emit_ok(
                    as_json,
                    "net.data",
                    res,
                    &format!("net {mode}"),
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
            NetCmd::Offline { force } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = net_set(&adb, &dev.serial, "offline", *force, 10.0)?;
                macro_record_step(
                    &store,
                    json!({ "action": "net", "mode": "offline", "force": force }),
                )?;
                emit_ok(
                    as_json,
                    "net.offline",
                    res,
                    "net offline",
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
            NetCmd::Online => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = net_set(&adb, &dev.serial, "online", false, 10.0)?;
                macro_record_step(&store, json!({ "action": "net", "mode": "online" }))?;
                emit_ok(as_json, "net.online", res, "net online", Some(&dev.serial));
                Ok(EXIT_OK)
            }
            NetCmd::Reset => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = net_set(&adb, &dev.serial, "reset", false, 10.0)?;
                macro_record_step(&store, json!({ "action": "net", "mode": "reset" }))?;
                emit_ok(
                    as_json,
                    "net.reset",
                    res,
                    "net reset (online)",
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Shade { sub } => {
            let open = matches!(sub, ShadeCmd::Open);
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
            let _g = store.lock(lock_to)?;
            let res = drv.shade(open)?;
            let label = if open { "shade.open" } else { "shade.close" };
            macro_record_step(&store, json!({ "action": "shade", "open": open }))?;
            emit_ok(
                as_json,
                label,
                res,
                if open { "shade opened" } else { "shade closed" },
                Some(&dev.serial),
            );
            Ok(EXIT_OK)
        }
        Commands::Battery { sub } => match sub {
            BatteryCmd::Status => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = battery_status(&adb, &dev.serial, 8.0)?;
                let msg = format!(
                    "battery={}% status={} temp={}C usb={}",
                    res["level_pct"],
                    res["status"].as_str().unwrap_or("unknown"),
                    res["temp_c"],
                    res["usb_powered"]
                );
                emit_ok(as_json, "battery.status", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            BatteryCmd::Set(args) => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = battery_set(
                    &adb,
                    &dev.serial,
                    args.level,
                    args.status.as_deref(),
                    args.unplug,
                    8.0,
                )?;
                let mut step = json!({ "action": "battery" });
                if let Some(l) = args.level {
                    step["level"] = json!(l);
                }
                if let Some(ref s) = args.status {
                    step["status"] = json!(s);
                }
                if args.unplug {
                    step["unplug"] = json!(true);
                }
                macro_record_step(&store, step)?;
                let msg = format!(
                    "battery mocked level={}% status={}",
                    res["battery"]["level_pct"],
                    res["battery"]["status"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "battery.set", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            BatteryCmd::Reset => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = battery_reset(&adb, &dev.serial, 8.0)?;
                macro_record_step(&store, json!({ "action": "battery", "reset": true }))?;
                let msg = format!(
                    "battery reset level={}% status={}",
                    res["battery"]["level_pct"],
                    res["battery"]["status"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "battery.reset", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Session { sub } => match sub {
            SessionCmd::Start {
                out_dir,
                pkg,
                record,
                max_seconds,
                bit_rate,
                size,
            } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = session_start(
                    &drv,
                    out_dir,
                    pkg.as_deref(),
                    *record,
                    *max_seconds,
                    *bit_rate,
                    size.as_deref(),
                )?;
                let rec_note = if res["recording"].as_bool() == Some(true) {
                    " recording=on"
                } else {
                    ""
                };
                let pkg_note = pkg
                    .as_ref()
                    .map(|p| format!(" pkg={p}"))
                    .unwrap_or_default();
                let msg = format!(
                    "session started out={}{pkg_note}{rec_note}",
                    res["out_dir"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "session.start", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            SessionCmd::Status => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = session_status(&drv);
                let msg = if res["active"].as_bool() == Some(true) {
                    format!(
                        "active out={} elapsed={}s recording={}",
                        res["out_dir"].as_str().unwrap_or(""),
                        res["elapsed_sec"],
                        res["recording_active"]
                    )
                } else {
                    "inactive".to_string()
                };
                emit_ok(as_json, "session.status", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            SessionCmd::Stop { out_dir } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = session_stop(&drv, out_dir.as_deref())?;
                let msg = format_session_summary(&res);
                emit_ok(as_json, "session.stop", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Logs {
            package,
            since,
            max_lines,
            min_level,
            crash_only,
            strict_attribution,
        } => {
            let (adb, dev, _) = make_driver(cli, 10.0)?;
            let res = fetch_package_logs(
                &adb,
                &dev.serial,
                package,
                if *since == 0 { None } else { Some(*since) },
                *max_lines,
                min_level,
                *crash_only,
                *strict_attribution,
                15.0,
            )?;
            let lines: Vec<&str> = res["entries"]
                .as_array()
                .map(|a| a.iter().filter_map(|e| e["line"].as_str()).collect())
                .unwrap_or_default();
            let text = if lines.is_empty() {
                format!("(no matching logs for {package})")
            } else {
                lines.join("\n")
            };
            emit_ok(as_json, "logs", res, &text, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Vitals { pkg } => {
            let (adb, dev, _) = make_driver(cli, 10.0)?;
            let res = fetch_vitals(&adb, &dev.serial, pkg.as_deref(), 12.0)?;
            let mut lines = vec![format!(
                "battery={}% temp={}C usb={} app={}",
                res["battery"]["level_pct"],
                res["battery"]["temp_c"],
                res["battery"]["usb_powered"],
                res["display"]["app_pkg"].as_str().unwrap_or("")
            )];
            if let Some(mem) = res.get("memory")
                && mem["available"].as_bool() == Some(true)
            {
                lines.push(format!("memory_pss={}KB", mem["total_pss_kb"]));
            }
            if let Some(gfx) = res.get("gfxinfo")
                && gfx["available"].as_bool() == Some(true)
            {
                lines.push(format!(
                    "gfx frames={} janky={} ({}%) p90={}ms p99={}ms",
                    gfx["total_frames"],
                    gfx["janky_frames"],
                    gfx["janky_pct"],
                    gfx["p90_ms"],
                    gfx["p99_ms"]
                ));
            }
            emit_ok(as_json, "vitals", res, &lines.join("\n"), Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Record { sub } => match sub {
            RecordCmd::Start {
                out_path,
                time_limit,
                bit_rate,
                size,
                overwrite,
            } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = record_start(
                    &adb,
                    &dev.serial,
                    &store,
                    out_path,
                    *time_limit,
                    *bit_rate,
                    size.as_deref(),
                    *overwrite,
                )?;
                let msg = format!(
                    "recording started pid={} out={}",
                    res["pid"],
                    res["local_out"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "record.start", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            RecordCmd::Status => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let res = record_status(&adb, &dev.serial, &store);
                let msg = format!("record status={}", res["status"].as_str().unwrap_or("idle"));
                emit_ok(as_json, "record.status", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            RecordCmd::Stop {
                out_path,
                overwrite,
            } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = record_stop(&adb, &dev.serial, &store, out_path.as_deref(), *overwrite)?;
                let msg = format!(
                    "saved {} ({} bytes)",
                    res["path"].as_str().unwrap_or(""),
                    res["bytes"]
                );
                emit_ok(as_json, "record.stop", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            RecordCmd::Discard => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = record_discard(&adb, &dev.serial, &store)?;
                emit_ok(
                    as_json,
                    "record.discard",
                    res,
                    "recording discarded",
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Wake => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            let meta = adb.wake(&dev.serial, 10.0)?;
            let msg = format!("awake={} locked={}", meta.awake, meta.locked);
            emit_ok(as_json, "wake", json!(meta), &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Stayon { mode } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let _g = store.lock(lock_to)?;
            let res = adb.set_stayon(&dev.serial, mode, 8.0)?;
            let msg = format!(
                "stayon {} -> {}",
                res["previous"].as_str().unwrap_or(""),
                res["current"].as_str().unwrap_or("")
            );
            emit_ok(as_json, "stayon", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Wifi { sub } => match sub {
            WifiCmd::Enable { port, tailscale } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = adb.wifi_enable(&dev, *port, *tailscale)?;
                store.save_wifi(&res)?;
                let msg = format!(
                    "wifi adb enabled: {} ({}; {})",
                    res["wifi_serial"].as_str().unwrap_or(""),
                    res["transport_security"]
                        .as_str()
                        .unwrap_or("lan_unencrypted"),
                    res["warning"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "wifi.enable", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            WifiCmd::Disable => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let saved = store.load_wifi();
                let recorded = saved
                    .as_ref()
                    .and_then(|v| v.get("wifi_serial"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let res = adb.wifi_disable(&dev.serial, recorded)?;
                store.clear_wifi();
                emit_ok(
                    as_json,
                    "wifi.disable",
                    res,
                    "restored usb adb",
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Ime { sub } => match sub {
            ImeCmd::Restore => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = drv.restore_ime()?;
                let msg = if res["restored"].as_bool() == Some(true) {
                    format!(
                        "restored IME -> {}",
                        res["previous_ime"].as_str().unwrap_or("")
                    )
                } else {
                    format!("no IME restore ({})", res["reason"].as_str().unwrap_or(""))
                };
                emit_ok(as_json, "ime.restore", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::State { sub } => match sub {
            StateCmd::Reset => {
                let (_, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let new_epoch = store.reset_refs()?;
                emit_ok(
                    as_json,
                    "state.reset",
                    json!({ "epoch": new_epoch }),
                    &format!("state reset to epoch={new_epoch}"),
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Mirror(args) => {
            let MirrorArgs {
                bind,
                port,
                fps,
                max_dim,
                quality,
                grid,
                grid_step,
                interactive,
                allow_remote,
                duration,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let res = run_mirror_server(
                adb,
                dev.clone(),
                store,
                MirrorConfig {
                    bind: bind.clone(),
                    port: *port,
                    fps: *fps,
                    max_dim: *max_dim,
                    quality: *quality,
                    grid: *grid,
                    grid_step: *grid_step,
                    interactive: *interactive,
                    allow_remote: *allow_remote,
                    duration_sec: *duration,
                    emit_ready_json: as_json,
                },
            )?;
            let msg = format!(
                "mirror stopped ({} frames in {}s)",
                res["frames_captured"], res["elapsed_sec"]
            );
            emit_ok(as_json, "mirror", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Pixel {
            coord,
            radius,
            expect,
            tolerance,
        } => {
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store);
            let res = inspect_pixel(&drv, coord, *radius, expect.as_deref(), *tolerance)?;
            let matched = res["matched"].as_bool();
            let msg = match matched {
                Some(true) => format!(
                    "pixel({},{})={} MATCHED {} (dist={})",
                    res["x"],
                    res["y"],
                    res["hex"].as_str().unwrap_or(""),
                    expect.as_deref().unwrap_or(""),
                    res["distance"]
                ),
                Some(false) => format!(
                    "pixel({},{})={} MISMATCH expected {} (dist={} > tol={})",
                    res["x"],
                    res["y"],
                    res["hex"].as_str().unwrap_or(""),
                    expect.as_deref().unwrap_or(""),
                    res["distance"],
                    tolerance
                ),
                None => format!(
                    "pixel({},{})={} rgb={}",
                    res["x"],
                    res["y"],
                    res["hex"].as_str().unwrap_or(""),
                    res["rgb"]
                ),
            };
            if matched == Some(false) {
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string(&json!({
                            "ok": false,
                            "command": "pixel",
                            "device": dev.serial,
                            "data": res,
                            "error": { "code": "color_mismatch", "message": msg },
                        }))
                        .unwrap()
                    );
                } else {
                    eprintln!("{msg}");
                }
                return Ok(EXIT_ERROR);
            }
            emit_ok(as_json, "pixel", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::DiffShot {
            before,
            after,
            out,
            threshold,
            crop,
        } => {
            let res = diff_screenshots(before, after, out.as_deref(), *threshold, crop.as_deref())?;
            let msg = format!(
                "changed={}/{} ({}%) mean_diff={} bbox={}",
                res["changed_pixels"],
                res["total_pixels"],
                res["changed_pct"],
                res["mean_diff"],
                res["diff_bbox"]
            );
            emit_ok(as_json, "diff-shot", res, &msg, None);
            Ok(EXIT_OK)
        }
        Commands::Watch(args) => {
            let WatchArgs {
                on_image,
                on_text,
                on_color,
                ocr,
                crop,
                scales,
                threshold,
                tolerance,
                then_action,
                interval,
                cooldown,
                max_triggers,
                timeout,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store);
            let res = run_watch(
                &drv,
                &WatchSpec {
                    on_image: on_image.clone(),
                    on_text: on_text.clone(),
                    on_color: on_color.clone(),
                    use_ocr: *ocr,
                    crop: crop.clone(),
                    scales: scales.clone(),
                    threshold: *threshold,
                    tolerance: *tolerance,
                    then_action: then_action.clone(),
                    interval: *interval,
                    cooldown: *cooldown,
                    max_triggers: *max_triggers,
                    timeout: *timeout,
                },
            )?;
            let msg = format!(
                "watch triggered {}x in {}s (action={})",
                res["triggers_count"], res["elapsed_sec"], then_action
            );
            emit_ok(as_json, "watch", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Dashcam(args) => {
            let DashcamArgs {
                out_dir,
                pkg,
                buffer_secs,
                duration,
                fps,
                max_dim,
                quality,
                stop_on_crash,
            } = args.as_ref();
            let (adb, dev, store) = make_driver(cli, 10.0)?;
            let drv = PhoneDriver::new(&adb, dev.clone(), store);
            let res = run_dashcam(
                &drv,
                out_dir,
                &DashcamConfig {
                    pkg: pkg.clone(),
                    buffer_secs: *buffer_secs,
                    duration_secs: *duration,
                    fps: *fps,
                    max_dim: *max_dim,
                    quality: *quality,
                    stop_on_crash: *stop_on_crash,
                },
            )?;
            let msg = format!(
                "dashcam saved {} frames (crash_lines={}, status={}, out={})",
                res["ring_frames_saved"],
                res["crash_lines"],
                res["status"].as_str().unwrap_or(""),
                res["out_dir"].as_str().unwrap_or("")
            );
            emit_ok(as_json, "dashcam", res, &msg, Some(&dev.serial));
            Ok(EXIT_OK)
        }
        Commands::Fleet { sub } => {
            if cli.serial.is_some() {
                return Err(PhontrolError::validation(
                    "conflicting_selector",
                    "Do not combine global `-s/--serial` with `fleet`; use `fleet <subcommand> --serials s1,s2`.",
                ));
            }
            match sub {
                FleetCmd::Status { serials } => {
                    let adb = RealAdb::new()?;
                    let state_dir = resolve_state_dir(cli.state_dir.as_deref());
                    let targets = resolve_fleet_serials_with_aliases(
                        &adb,
                        serials.as_deref(),
                        Some(&state_dir),
                    )?;
                    let res = run_fleet_status(&adb, &targets);
                    let lines: Vec<String> = res["devices"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|d| {
                                    let ser = d["serial"].as_str().unwrap_or("");
                                    if d["ok"].as_bool() == Some(true) {
                                        format!(
                                            "{ser}\t{}x{} app={} bat={}% ({}ms)",
                                            d["display"]["width"],
                                            d["display"]["height"],
                                            d["display"]["app_pkg"].as_str().unwrap_or(""),
                                            d["battery"]["level_pct"],
                                            d["elapsed_ms"]
                                        )
                                    } else {
                                        format!(
                                            "{ser}\tERR {}",
                                            d["error"]["message"].as_str().unwrap_or("failed")
                                        )
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let failed = res["failed"].as_u64().unwrap_or(0);
                    if failed == 0 {
                        emit_ok(as_json, "fleet.status", res, &lines.join("\n"), None);
                        Ok(EXIT_OK)
                    } else {
                        if as_json {
                            println!(
                                "{}",
                                serde_json::to_string(&json!({
                                    "ok": false,
                                    "command": "fleet.status",
                                    "data": res,
                                    "error": {
                                        "code": "fleet_partial_failure",
                                        "message": format!("{failed} fleet device(s) failed."),
                                    }
                                }))
                                .unwrap()
                            );
                        } else {
                            println!("{}", lines.join("\n"));
                        }
                        Ok(EXIT_ERROR)
                    }
                }
                FleetCmd::Macro {
                    path,
                    serials,
                    continue_on_error,
                } => {
                    let adb = RealAdb::new()?;
                    let state_dir = resolve_state_dir(cli.state_dir.as_deref());
                    let targets = resolve_fleet_serials_with_aliases(
                        &adb,
                        serials.as_deref(),
                        Some(&state_dir),
                    )?;
                    let (res, code) = run_fleet_macro(
                        &adb,
                        &state_dir,
                        &targets,
                        path,
                        *continue_on_error,
                        lock_to,
                    )?;
                    let msg = format!(
                        "fleet macro: {}/{} succeeded ({}ms)",
                        res["succeeded"], res["total"], res["elapsed_ms"]
                    );
                    if code == EXIT_OK {
                        emit_ok(as_json, "fleet.macro", res, &msg, None);
                    } else if as_json {
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "ok": false,
                                "command": "fleet.macro",
                                "data": res,
                                "error": { "code": "fleet_partial_failure", "message": msg }
                            }))
                            .unwrap()
                        );
                    } else {
                        eprintln!("{msg}");
                    }
                    Ok(code)
                }
                FleetCmd::Exec { serials, args } => {
                    let adb = RealAdb::new()?;
                    let state_dir = resolve_state_dir(cli.state_dir.as_deref());
                    let targets = resolve_fleet_serials_with_aliases(
                        &adb,
                        serials.as_deref(),
                        Some(&state_dir),
                    )?;
                    let (res, code) =
                        run_fleet_exec(&targets, args, cli.state_dir.as_deref(), lock_to)?;
                    let msg = format!(
                        "fleet exec: {}/{} succeeded ({}ms)",
                        res["succeeded"], res["total"], res["elapsed_ms"]
                    );
                    if code == EXIT_OK {
                        emit_ok(as_json, "fleet.exec", res, &msg, None);
                    } else if as_json {
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "ok": false,
                                "command": "fleet.exec",
                                "data": res,
                                "error": { "code": "fleet_partial_failure", "message": msg }
                            }))
                            .unwrap()
                        );
                    } else {
                        eprintln!("{msg}");
                    }
                    Ok(code)
                }
            }
        }
        Commands::Call { sub } => match sub {
            CallCmd::Status => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = call_status(&adb, &dev.serial, 10.0)?;
                let msg = format!(
                    "call={} voice={} data={} operator={}",
                    res["call_state"].as_str().unwrap_or(""),
                    res["voice_reg_state"].as_str().unwrap_or(""),
                    res["data_reg_state"].as_str().unwrap_or(""),
                    res["operator"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "call.status", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            CallCmd::Dial { number } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = call_dial(&adb, &dev.serial, number)?;
                let msg = format!("dialer opened: {}", res["number"].as_str().unwrap_or(""));
                emit_ok(as_json, "call.dial", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            CallCmd::Place { number, confirm } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = call_place(&adb, &dev.serial, number, *confirm)?;
                let msg = format!("calling {}", res["number"].as_str().unwrap_or(""));
                emit_ok(as_json, "call.place", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            CallCmd::Answer => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = call_answer(&adb, &dev.serial)?;
                let msg = format!(
                    "answer key sent (after_state={})",
                    res["after_state"].as_str().unwrap_or("unknown")
                );
                emit_ok(as_json, "call.answer", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            CallCmd::End => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = call_end(&adb, &dev.serial)?;
                let msg = format!(
                    "end key sent (after_state={})",
                    res["after_state"].as_str().unwrap_or("unknown")
                );
                emit_ok(as_json, "call.end", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Sms { sub } => match sub {
            SmsCmd::List {
                box_name,
                limit,
                from_filter,
                include_mms,
            } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = sms_list_with_options(
                    &adb,
                    &dev.serial,
                    box_name,
                    *limit,
                    from_filter.as_deref(),
                    *include_mms,
                )?;
                let lines: Vec<String> = res["messages"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|m| {
                                let proto = m["protocol"].as_str().unwrap_or("sms");
                                let kind = m["type"].as_str().unwrap_or("");
                                let tag = if proto == "sms" {
                                    kind.to_string()
                                } else {
                                    format!("{kind}, {proto}")
                                };
                                format!(
                                    "[{}] {} ({}): {}",
                                    m["id"],
                                    sanitize_terminal_text(
                                        m["address"].as_str().unwrap_or(""),
                                        false
                                    ),
                                    tag,
                                    sanitize_terminal_text(m["body"].as_str().unwrap_or(""), false)
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let text = if lines.is_empty() {
                    if *include_mms {
                        format!("(no SMS/MMS/RCS messages in {box_name})")
                    } else {
                        format!(
                            "(no SMS messages in {box_name}; pass --include-mms for MMS/RCS or use `phontrol digest`)"
                        )
                    }
                } else {
                    lines.join("\n")
                };
                emit_ok(as_json, "sms.list", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            SmsCmd::Draft { number, body } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = sms_draft(&adb, &dev.serial, number, body)?;
                let msg = format!(
                    "sms draft opened for {} ({} chars)",
                    res["number"].as_str().unwrap_or(""),
                    res["body_len"]
                );
                emit_ok(as_json, "sms.draft", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            SmsCmd::Send {
                number,
                body,
                confirm,
            } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let drv = PhoneDriver::new(&adb, dev.clone(), store.clone());
                let _g = store.lock(lock_to)?;
                let res = sms_send(&drv, number, body, *confirm)?;
                let msg = format!(
                    "sms send control tapped for {} ({} chars; verify in `phontrol sms list --box sent`)",
                    res["number"].as_str().unwrap_or(""),
                    res["body_len"]
                );
                emit_ok(as_json, "sms.send", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Contacts { sub } => match sub {
            ContactsCmd::List { limit } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = contacts_list(&adb, &dev.serial, None, *limit)?;
                let lines: Vec<String> = res["contacts"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|c| {
                                format!(
                                    "{}\t{}",
                                    sanitize_terminal_text(c["name"].as_str().unwrap_or(""), false),
                                    sanitize_terminal_text(
                                        c["phone"].as_str().unwrap_or(""),
                                        false
                                    )
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let text = if lines.is_empty() {
                    "(no contacts found)".to_string()
                } else {
                    lines.join("\n")
                };
                emit_ok(as_json, "contacts.list", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            ContactsCmd::Search { query, limit } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = contacts_list(&adb, &dev.serial, Some(query), *limit)?;
                let lines: Vec<String> = res["contacts"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|c| {
                                format!(
                                    "{}\t{}",
                                    sanitize_terminal_text(c["name"].as_str().unwrap_or(""), false),
                                    sanitize_terminal_text(
                                        c["phone"].as_str().unwrap_or(""),
                                        false
                                    )
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let text = if lines.is_empty() {
                    format!("(no contacts matching {query:?})")
                } else {
                    lines.join("\n")
                };
                emit_ok(as_json, "contacts.search", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Msg { sub } => match sub {
            MsgCmd::Whatsapp { number, text } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = msg_open_app(&adb, &dev.serial, "whatsapp", number, text)?;
                let msg = format!(
                    "opened whatsapp chat for {} ({} chars)",
                    res["target"].as_str().unwrap_or(""),
                    res["text_len"]
                );
                emit_ok(as_json, "msg.whatsapp", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            MsgCmd::Telegram { target, text } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = msg_open_app(&adb, &dev.serial, "telegram", target, text)?;
                let msg = format!(
                    "opened telegram chat for {} ({} chars)",
                    res["target"].as_str().unwrap_or(""),
                    res["text_len"]
                );
                emit_ok(as_json, "msg.telegram", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Browser { sub } => match sub {
            BrowserCmd::Open { url, pkg } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = browser_open(&adb, &dev.serial, url, pkg.as_deref())?;
                let msg = format!(
                    "opened {} in {}",
                    res["url"].as_str().unwrap_or(""),
                    res["package"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "browser.open", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            BrowserCmd::Tabs { socket } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = browser_list_tabs(&adb, &dev.serial, socket, 10.0)?;
                let lines: Vec<String> = res["tabs"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|t| {
                                format!(
                                    "{}\t{}\t{}",
                                    sanitize_terminal_text(t["id"].as_str().unwrap_or(""), false),
                                    sanitize_terminal_text(
                                        t["title"].as_str().unwrap_or(""),
                                        false
                                    ),
                                    sanitize_terminal_text(t["url"].as_str().unwrap_or(""), false)
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let text = if lines.is_empty() {
                    "(no open Chrome tabs)".to_string()
                } else {
                    lines.join("\n")
                };
                emit_ok(as_json, "browser.tabs", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            BrowserCmd::Eval {
                expression,
                tab,
                socket,
                timeout,
            } => {
                let (adb, dev, store) = make_driver(cli, 10.0)?;
                let _g = store.lock(lock_to)?;
                let res = browser_eval(
                    &adb,
                    &dev.serial,
                    expression,
                    tab.as_deref(),
                    socket,
                    *timeout,
                )?;
                let text = match &res["value"] {
                    Value::String(s) => sanitize_terminal_text(s, true),
                    other => sanitize_terminal_text(
                        &serde_json::to_string_pretty(other).unwrap_or_default(),
                        true,
                    ),
                };
                emit_ok(as_json, "browser.eval", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            BrowserCmd::Text {
                tab,
                socket,
                max_chars,
                timeout,
            } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = browser_extract(
                    &adb,
                    &dev.serial,
                    "text",
                    tab.as_deref(),
                    socket,
                    *max_chars,
                    *timeout,
                )?;
                let text = format!(
                    "{} ({})\n\n{}",
                    sanitize_terminal_text(res["title"].as_str().unwrap_or(""), false),
                    sanitize_terminal_text(res["url"].as_str().unwrap_or(""), false),
                    sanitize_terminal_text(res["content"].as_str().unwrap_or(""), true)
                );
                emit_ok(as_json, "browser.text", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            BrowserCmd::Html {
                tab,
                socket,
                max_chars,
                timeout,
            } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = browser_extract(
                    &adb,
                    &dev.serial,
                    "html",
                    tab.as_deref(),
                    socket,
                    *max_chars,
                    *timeout,
                )?;
                let text = sanitize_terminal_text(res["content"].as_str().unwrap_or(""), true);
                emit_ok(as_json, "browser.html", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            BrowserCmd::Cdp {
                port,
                socket,
                duration,
            } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = run_browser_cdp_bridge(
                    adb,
                    dev.serial.clone(),
                    *port,
                    socket.clone(),
                    *duration,
                )?;
                let msg = format!(
                    "cdp bridge stopped ({} connections in {}s)",
                    res["connections_handled"], res["elapsed_sec"]
                );
                emit_ok(as_json, "browser.cdp", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
        },
        Commands::Tunnel { sub } => match sub {
            TunnelCmd::Add {
                device_port,
                host_port,
                rebind,
                allow_wildcard,
            } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = tunnel_add(
                    &adb,
                    &dev.serial,
                    *device_port,
                    *host_port,
                    *rebind,
                    *allow_wildcard,
                )?;
                let msg = format!(
                    "tunnel active: device tcp:{device_port} -> {}:{} ({})",
                    res["adb_server_host"].as_str().unwrap_or("127.0.0.1"),
                    host_port,
                    res["warning"].as_str().unwrap_or("")
                );
                emit_ok(as_json, "tunnel.add", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            TunnelCmd::List => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = tunnel_list(&adb, &dev.serial)?;
                let lines: Vec<String> = res["tunnels"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|t| {
                                format!(
                                    "{} -> {}",
                                    t["remote"].as_str().unwrap_or(""),
                                    t["local"].as_str().unwrap_or("")
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let text = if lines.is_empty() {
                    "(no active reverse tunnels)".to_string()
                } else {
                    lines.join("\n")
                };
                emit_ok(as_json, "tunnel.list", res, &text, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            TunnelCmd::Remove { device_port } => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = tunnel_remove(&adb, &dev.serial, *device_port)?;
                let msg = format!("removed tunnel tcp:{device_port}");
                emit_ok(as_json, "tunnel.remove", res, &msg, Some(&dev.serial));
                Ok(EXIT_OK)
            }
            TunnelCmd::Clear => {
                let (adb, dev, _) = make_driver(cli, 10.0)?;
                let res = tunnel_clear(&adb, &dev.serial)?;
                emit_ok(
                    as_json,
                    "tunnel.clear",
                    res,
                    "cleared all reverse tunnels",
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            }
        },
        Commands::Mcp => {
            run_mcp_stdio(cli.serial.as_deref(), cli.state_dir.clone(), lock_to)?;
            Ok(EXIT_OK)
        }
        Commands::Shell { command } => {
            let (adb, dev, _) = make_driver(cli, 10.0)?;
            let raw_cmd = command.join(" ");
            let proc = adb.shell_raw(&dev.serial, &raw_cmd, 60.0, false)?;
            if as_json {
                if proc.returncode != 0 {
                    println!(
                        "{}",
                        serde_json::to_string(&json!({
                            "ok": false,
                            "command": "shell",
                            "device": dev.serial,
                            "error": {
                                "code": "shell_failed",
                                "message": format!("Remote shell exited with status {}.", proc.returncode),
                                "returncode": proc.returncode,
                                "stdout": proc.stdout,
                                "stderr": proc.stderr,
                            },
                        }))
                        .unwrap()
                    );
                    return Ok(EXIT_ERROR);
                }
                emit_ok(
                    as_json,
                    "shell",
                    json!({ "returncode": proc.returncode, "stdout": proc.stdout, "stderr": proc.stderr }),
                    "",
                    Some(&dev.serial),
                );
                Ok(EXIT_OK)
            } else {
                if !proc.stdout.is_empty() {
                    print!("{}", proc.stdout);
                }
                if !proc.stderr.is_empty() {
                    eprint!("{}", proc.stderr);
                }
                Ok(proc.returncode)
            }
        }
        Commands::IosDaemon { .. } => unreachable!(),
    }
}
