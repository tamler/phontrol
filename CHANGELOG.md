# Changelog

All notable changes to `phontrol` are documented in this file.

## [0.12.0] - 2026-12-15

### Added — Headless Native-Client Mirror Protocol & Source-Level Privacy Blanking
- **Immediate JSON readiness line (`phontrol mirror --json`):**
  - Emits one flushed JSON readiness line to stdout as soon as the HTTP listener binds (`{"ok":true,"event":"ready","url":"...","stream_url":"...","state_url":"...","frame_url":"...","privacy_url":"...","token":"<hex>","serial":"...","platform":"...","interactive":true|false}`), eliminating HTML scraping for `CONTROL_TOKEN` and TCP startup polling for native clients (egui, Swift, Tauri, Python).
- **Native HTTP client control & `GET /frame.jpg` `X-Frame-Seq` (`src/mirror.rs`):**
  - `POST /tap`, `/swipe`, `/key`, `/type`, and `/privacy` accept token-authenticated requests from native HTTP clients that omit the browser `Origin` header (while still enforcing loopback `Host` and rejecting cross-origin `Origin` headers).
  - `GET /frame.jpg` now returns `X-Frame-Seq: <n>` (and `X-Privacy-Blanked: 1` while blanked).
- **Source-level mirror privacy blanking (`POST /privacy`):**
  - `POST /privacy {"blank": true|false, "label": "..."}` (token-authenticated, works in both read-only and interactive modes) replaces live pixels at the source across `GET /stream` and `GET /frame.jpg` with an amber-padlock privacy shield frame, suppresses `refs`/`events` in `GET /state.json`, and exposes `privacy_blank` / `privacy_label` in `/state.json` and the built-in viewer.

## [0.11.3] - 2026-12-15

### Fixed — Mirror Stream Disconnect Reaping & Zero-503 Oldest-Client Eviction
- **Prompt `CLOSE_WAIT` reaping on `GET /stream` (`src/mirror.rs`):**
  - Added a non-blocking TCP `peek()` peer-disconnect check every 100ms in the `/stream` loop so closed/reloaded browser tabs or half-closed proxy connections drop immediately even on static VFR H.264 screens instead of lingering in `CLOSE_WAIT`.
- **Raised stream cap & oldest-client eviction (`src/mirror.rs`):**
  - Raised `MAX_STREAM_CLIENTS` from 4 to 12 (`MAX_CONCURRENT_CONNS` 16 -> 32) and replaced hard `503 too many concurrent stream clients` rejections with oldest-client eviction via `StreamRegistry` (and exposed `active_streams` in `/state.json`).
  - Changed `reconnectStream()` URL construction from backticks to single-quoted `'/stream?t=' + Date.now()` for clean compatibility with reverse-proxy HTML path rewriters.

## [0.11.2] - 2026-12-15

### Added & Fixed
- **`phontrol share --component <pkg/.Activity>` (`src/intents.rs`, `src/cli.rs`, `src/batch.rs`, `src/mcp.rs`):**
  - Added optional `--component <pkg/.Activity>` (and matching `component` field in `batch` and `phontrol_share` MCP) to pass `-n <component>` directly on `ACTION_SEND`, bypassing Android `ResolverActivity` chooser sheets when an app registers multiple share targets (e.g., Post vs Chat). Strictly validates component names and rejects conflicting `--to` / `--component` package prefixes.
  - Fixed swapped `text` / `to` argument order in `phontrol_share` MCP dispatch.
- **Interactive mirror viewer conveniences (`src/mirror.rs`):**
  - Added debounced trackpad/mouse-wheel-to-swipe and an inline `Type to phone...` toolbar form wired to `POST /type`.

## [0.11.1] - 2026-12-15

### Fixed & Improved — Low-Latency Mirror Streaming, VFR Stale Tolerance & Zero-Scroll Viewer
- **Low-latency Android H.264 -> MJPEG pipeline (`src/mirror.rs`):**
  - Added `-flags low_delay -threads 1 -flush_packets 1` alongside FFmpeg-8-safe `-probesize 32768 -analyzeduration 100000 -fps_mode passthrough -strict unofficial` (eliminating multi-frame H.264 decoder reorder buffering and cutting action-to-JPEG latency nearly in half while avoiding FFmpeg 8's `-fflags nobuffer` H.264 probe failure).
  - Automatically uses `screenrecord --time-limit 0` on Android 13+ (`ro.build.version.sdk >= 33`) to eliminate 180s segment restarts (falling back to `--time-limit 180` on Android <=12).
- **Static VFR screens never lock out clicks (`src/mirror.rs`):**
  - Separated stream health (`last_healthy_at`, refreshed every 500ms while `screenrecord` is alive) from `last_frame_at` (`frame_age_ms`), so static VFR screens no longer flip `stale: true` or reject interactive `/tap`/`/swipe`/`/key`/`/type` calls, while dead/disconnected devices still fail closed after 5s.
  - Added 2.5s MJPEG keepalive frame re-emission on `GET /stream` (supporting query-string cache-busters like `/stream?t=...`) and exposed `"seq"` in `/state.json`.
- **Built-in viewer polish (`src/mirror.rs`):**
  - Made the built-in viewer zero-scroll (`height: 100%; overflow: hidden;` flex viewport) and added automatic `/stream` reconnect on `error`, tab resume, or stalled frame load.

## [0.11.0] - 2026-12-15

### Added — Layer-1 Parity: Structured VPN State, Global Alias Fallback, Shade Primitive & Cross-Platform High-FPS Mirror
- **Structured VPN state in `phontrol net status` (`src/conditions.rs`, `src/ios/coredevice.rs`, `src/ios/driver.rs`):**
  - Android `net status` now parses `dumpsys vpn_management` + `ip -o -f inet addr show` and emits `vpn_active`, `vpn_pkg`, `vpn_session`, `vpn_region`, and `vpn_interface` (while avoiding Tailscale-only false positives).
  - iOS (`CoreDevice` / `DeviceInfoClient::network_information()` + running NetworkExtension check) and macOS iOS Simulator (`scutil --nc list`) now support `phontrol net status` directly with the same structured VPN fields.
- **Global `aliases.json` fallback for custom `--state-dir` (`src/state.rs`, `src/devices.rs`):**
  - When `-s <alias> --state-dir <custom_dir>` is passed and `<custom_dir>/aliases.json` does not define `<alias>`, resolution and `devices --details` now fall back to the default global `aliases.json` (custom `--state-dir` entries always take precedence on conflict; disable with `PHONTROL_NO_GLOBAL_ALIASES=1`; `alias set`/`remove` continue writing strictly to `--state-dir`).
- **Notification shade primitive (`phontrol shade open|close` + MCP `phontrol_shade`):**
  - First-class `shade open` / `shade close` wrapping `cmd statusbar expand-notifications` / `collapse` on Android (with edge-swipe fallback) and top/bottom edge swipes on iOS & Simulator. Added matching `phontrol_shade` tool (27th MCP tool) and fixed iOS `phontrol_key` MCP parameter mapping.
- **Cross-platform high-FPS `phontrol mirror` (`src/mirror.rs`, `src/cli.rs`):**
  - Generalized `mirror` behind `MirrorBackend` supporting Android, physical iPhone (CoreDevice/WDA), and iOS Simulator (`ios-sim`), with zero-lag `Condvar` `/stream` frame delivery and `--fps` raised to `1..=30`.
  - Added hardware-accelerated Android `screenrecord --output-format=h264 | ffmpeg` MJPEG streaming (`transport: "h264"`) with automatic seamless fallback to `screencap -p` polling (`transport: "poll"`).
  - Added token-authenticated interactive `POST /swipe`, `POST /key`, and `POST /type` routes alongside `POST /tap`, plus drag-to-swipe and Back/Home/Recents controls in the built-in browser viewer.

## [0.10.1] - 2026-12-15

### Fixed & Improved
- **Pure-Rust AMFI Developer Mode Diagnostics (`src/ios/discovery.rs`, `src/ios/coredevice.rs`, `src/doctor.rs`, `src/cli.rs`):**
  - Enabled `idevice`'s pure-Rust `amfi` client (zero new crates, zero Xcode required) to query iPhone Developer Mode status directly over USB lockdown.
  - `phontrol devices --details` now reports `developer_mode` in JSON and flags `dev_mode=off` when disabled; `phontrol doctor` emits an explicit `ios_developer_mode` check with exact Settings instructions.
  - `phontrol --platform ios screen` and `shot` now preserve and surface the real CoreDevice error (or crisp `ios_developer_mode_disabled` guidance) instead of falling through to a generic WDA `"device refused connection"` message.
- **Cross-Platform CI & Windows Release Reliability (`src/main.rs`, `src/ios/sim.rs`, `.github/workflows/release.yml`):**
  - Spawned an explicit 8 MiB main stack thread in `src/main.rs` to prevent 1 MiB stack overflows in debug builds on `x86_64-pc-windows-msvc`.
  - Fixed Linux non-macOS clippy warnings in `src/ios/sim.rs` and switched the GitHub Release upload step in `release.yml` to `shell: bash` so Windows runners upload `phontrol-windows-x86_64.zip` cleanly.

## [0.10.0] - 2026-12-15

### Added — Pure-Rust iPhone, iOS Simulator & Windows Support
- **Pure-Rust iOS 27+ CoreDevice Backend (`src/ios/`, default `ios` feature, optional `--no-default-features` Android-only build):**
  - Built on pure-Rust `jkcoxson/idevice` (`ring`/`rustls` + `jktcp` userspace IPv6 tunnel, zero Go, zero Xcode required on iOS 27+, works on macOS, Linux, and Windows).
  - Pure-Rust **`remoteAXService`** DTX/NSKeyedArchiver client (`src/ios/rax.rs`) walking live iOS 27+ accessibility trees into `phontrol`'s `[epoch.n]` ref engine, `--diff`, `-i`, `find-text`, `scroll-to`, and `assert`.
  - CoreDevice **Universal HID** touch/long-press/swipe using 24 MHz mach-tick timestamps, Indigo hardware buttons, lazy display media stream with 30s idle auto-stop, and `localOnly` pasteboard typing (`sourceMetadata`) that never overwrites host Mac/iPad Universal Clipboard.
  - In-binary cross-platform warm session daemon (`phontrol __ios-daemon`, loopback TCP + 256-bit random bearer token in `0600` state file, auto-exits after 5m idle).
- **iOS 17.4–26 WebDriverAgent & macOS iOS Simulator Support (`src/ios/wda.rs`, `src/ios/sim.rs`, `src/ios/driver.rs`):**
  - Automatic USB WDA fallback (`idevice::services::wda`) + XCUIElement XML parser (UIKit points -> pixel scaling, `SecureTextField` `"••••"` redaction, scroll-view clipping).
  - Native macOS iOS Simulator support (`--platform ios-sim` via `xcrun simctl` + optional WDA + Apple Vision `--ocr-auto`).
- **Unified Multi-Platform CLI, Aliases, Doctor & MCP (`src/devices.rs`, `src/doctor.rs`, `src/cli.rs`, `src/mcp.rs`):**
  - `phontrol devices --details`, `alias set|list|remove`, `doctor`, and `mcp` seamlessly discover and route Android, physical iPhones, and booted iOS Simulators; added global `--platform <android|ios|ios-sim>` (`PHONTROL_PLATFORM`) and clean `unsupported_on_ios` errors for Android-only OS commands.
- **Windows First-Class Support (`src/adb.rs`, `src/u2.rs`, `install.ps1`, `.github/workflows/`):**
  - Added `adb.exe` / `curl.exe` support, SHA-256 verified `install.ps1` PowerShell installer, and `windows-latest` (`x86_64-pc-windows-msvc`) CI + GitHub Release zip/checksum builds.

## [0.9.2] - 2026-12-13

### Added
- **`phontrol sms list --include-mms` (SMS + MMS + mirrored Google Messages RCS):** Optionally queries `content://mms/*`, `content://mms/part` (`ct='text/plain'`), and `content://mms/addr` (with per-message `content://mms/<id>/addr` fallback for older Android builds) to merge MMS and Google Messages' mirrored RCS text messages (`protocol: "rcs" | "mms" | "sms"`) with normalized millisecond timestamps, `PduHeaders` sender/recipient selection, and `--from` filtering. Added matching `include_mms` boolean parameter to `phontrol_sms_list` in `phontrol mcp` and clarified SMS vs. RCS (`digest`/`notifications`) in CLI help, `README.md`, and `SKILL.md`.

## [0.9.1] - 2026-12-13

### Fixed
- **`phontrol setup` (`u2.apk` download URL 404):** Updated `U2_APK_URL` in `src/u2.rs` from the non-existent `raw.githubusercontent.com/.../3.10.2/uiautomator2/assets/u2.apk` path (upstream excludes `u2.apk` from git and publishes it on GitHub Releases) to the canonical upstream release asset `https://github.com/openatx/uiautomator2/releases/download/u2-0.5.3/u2.apk` (exact same pinned SHA-256 `1804058062b1ff29e122e843ca39573ff74cf465f7b29610e2cd59493c1aa5d9`), enforced `--proto =https --tlsv1.2` on `curl`, and cleaned up temp files on all error paths.

## [0.9.0] - 2026-12-13

### Added — Device Identity & Local Aliases
- **`phontrol devices --details` (`src/devices.rs`):** Parallel bounded-pool device enrichment reporting `hardware_serial` (unified `ro.serialno` / `ro.boot.serialno` placeholder filtering), `device_key`, `android_version`, `sdk_int`, `manufacturer`, `model`, `transport` (`usb`/`tcp`/`emulator`), `wifi_ip` (validated `wlan*` IPv4), `tailscale_ip` (`tailscale0` `100.64.0.0/10`), `battery_pct`, `locked`, `lock_known`, `app_pkg`, and unambiguously matched `aliases`.
- **`phontrol alias <set|list|remove>` (`src/devices.rs`, `src/state.rs`):** Private (`0600`) local alias store (`<state_dir>/aliases.json`) with duplicate-key & Unix permission validation, transparent resolution across `-s/--serial`, `PHONTROL_SERIAL`, `doctor`, `fleet --serials`, and `mcp`, and hardware-serial verification so aliases seamlessly follow phones across USB <-> Tailscale transport switches while blocking reused-IP hijacks and failing closed (`alias_ambiguous`) on duplicate hardware serials.
- **Fleet & Selector Hardening:** Attached ADB serials in any state (`device`/`offline`/`unauthorized`) always win over colliding aliases; `fleet exec` pins concrete serials via `PHONTROL_EXACT_SERIAL=1` and blocks nested `alias` commands; blank `-s` / MCP `serial` overrides normalize cleanly; `--lock-timeout` rejects non-finite / out-of-range values with `checked_add` and contention-only retry; plain CLI output sanitizes terminal control chars across `devices`, `alias`, `doctor`, and stderr errors.
- **MCP Parity:** Added `phontrol_devices` (26 strictly validated MCP tools) and transparent alias resolution.

## [0.8.0] - 2026-12-13

### Added — Universal Navigation, Search & Assert Primitives
- **`phontrol scroll-to <query>`:** 1-turn scroll-until-found (`--direction down|up|left|right`, `--max-scrolls 6`, `--exact`, `--ocr`, `--tap`, `--after`) with early `end_of_list` / `app_changed` detection, live pre-tap re-verification + disabled/OCR-overlap guards, zero `refs.json` mutation on misses/rejections, and preserved action receipts if macro recording fails after a tap.
- **`phontrol assert`:** 1-call deterministic state verification (`--text`, `--gone`, `--pkg`, `--not-pkg`, `--unlocked`, `--ocr`) matching full un-truncated password-redacted labels + visible hints, requiring affirmative keyguard markers for `--unlocked` and non-empty text evidence for `--gone`, exiting `2` (`assertion_failed`) on failure, and recording only passing assertions under the device lock.
- **`phontrol find-text <query>`:** Zero-mutation targeted screen query (`--exact`, `--ocr`, `--ocr-fallback`, `--max-matches 50`) returning live `[epoch.n]` refs, coordinates, `total_matches`, and `truncated` without dumping the full UI tree or touching `refs.json` on misses.
- **`phontrol wait --any-text` & `--not-pkg`:** Repeatable `--any-text` matches the first outcome to appear (returning `matched_text`), `--not-pkg` waits for splash/handoff transitions, OCR waits recompute remaining deadlines before each blocking call, and post-capture window checks prevent mixing package A with text from B.
- **Batch & MCP Parity:** Added `scroll_to` and `assert` (plus `any_text` / `not_pkg` on `wait`) to `batch` / `macro` with structured error `data` preserved; expanded opt-in `phontrol mcp` to 25 tools (`phontrol_scroll_to`, `phontrol_find_text`, `phontrol_assert`, plus `stable_frame` & `samples` on `phontrol_wait`) preserving structured error codes & `data`.

## [0.7.0] - 2026-12-12

### Added — Agent Context & Turn-Saver Release
- **1-Call Stateful Alert & Info Rollup (`phontrol digest`, `src/digest.rs`):**
  - Combines app notifications (grouped `by_app`), new SMS (ascending `_id` pagination scoped by Android user ID), call state, and device health alerts (`low_battery`, `high_temp`, `network_offline`, `call_ringing`, `screen_locked`) into one compact call.
  - Stateful cursor (`--since-last`, `--cursor <name>`, `--peek`, `--reset`, `--pkg pkg1,pkg2`, `--redact`, `--max-items`, `--no-sms`): emits `no new updates (bat=... wifi=... call=...)` when idle, checkpoints only delivered items (`notifications_more_pending` / `sms_more_pending`), tracks active-set transitions on full un-truncated notification fields, preserves per-probe health state on partial failures, and fails closed on corrupt cursor files unless `--reset` is passed.
  - Zero-token background watcher (`--follow --interval <sec> [--duration <sec>] [--out <path.jsonl>]`): enforces regular-file `0600` permissions on the open descriptor, commits cursors strictly after durable sink write+flush, and returns an error if all polls fail.
- **Interactive-Only Screen Filter (`phontrol screen --interactive` / `-i`):**
  - Preserves `long-clickable` and `checkable` states in XML parsing, filters noisy feeds down to interactive controls while retaining full-tree `[epoch.n]` ref numbers, omits static OCR boxes in interactive mode, and safely resets diff baselines across mode switches.
- **1-Turn Atomic Form Filler (`phontrol fill`):**
  - Preflight-matches every `--field "Label=Value"` input (by label, hint, or resource-id tail) and exact `--submit` button identity before mutating anything; activates `AdbKeyboard` once per form, re-resolves live bounds and focus after taps, never echoes field values in error messages or `fleet exec` JSON reports, rejects execution while macro recording is active, and reports completed field names on partial failure.
- **Inline Post-Action Diff (`--after [--after-ms 350] [--session S]`):**
  - Added to `tap`, `hold`, `tap-text`, `type`, `scroll`, `swipe`, `key`, and `fill`. Preserves the session's `interactive_only` and `max_elements` baseline settings, strips redundant `elements`/`ocr` arrays on `diff`/`no_change`, and always returns `action_completed: true` + `after_error` if observation fails so callers never retry blindly.
- **MCP, CLI & CI Polish:**
  - Expanded `phontrol mcp` to 22 strictly validated tools (`phontrol_digest`, `phontrol_fill`, and `interactive` on `phontrol_screen`) with unified upfront validation.
  - Boxed large CLI subcommand arg structs to shrink debug stack usage, switched `src/browser.rs` SHA-1 loop to `as_chunks::<64>().0` for Rust 1.100 Clippy cleanliness, and removed redundant `package.homepage` from `Cargo.toml`.

## [0.6.0] - 2026-12-12

### Added — Direct Phone Comms & Real Mobile Chrome CDP Bridge
- **Direct Calls, SMS, Contacts & Messaging (`src/comms.rs`):**
  - `phontrol call status|dial|place --confirm|answer|end`: parses `dumpsys telephony.registry` safely, blocks MMI/USSD `*`/`#` codes, requires `--confirm` for `call place`, and checks call-state preconditions before sending `KEYCODE_CALL`/`KEYCODE_ENDCALL`.
  - `phontrol sms list|draft|send --confirm` & `phontrol contacts list|search`: queries active Android user (`--user <uid>`) directly via `content query` with zero screen capture, anchored multi-line row parsing, leak-safe provider diagnostics, and role-holder + recipient + draft + clickable-Send verification on `sms send`.
  - `phontrol msg whatsapp|telegram`: validates E.164 international numbers / Telegram handles and opens prefilled chats pinned to the target app (`com.whatsapp` / `org.telegram.messenger`).
- **Real Mobile Chrome CDP Bridge & Dev Tunnels (`src/browser.rs`, `src/adb.rs`):**
  - Native zero-subprocess ADB `localabstract:<socket>` transport (`validate_socket_name` enforces Android's 107-byte limit).
  - `phontrol browser open|tabs|text|html|eval`: pure-Rust RFC 6455 WebSocket client with SHA-1 `Sec-WebSocket-Accept` verification, strict server-frame validation, monotonic end-to-end deadlines, and in-browser `--max-chars` slicing (zero screenshots or OCR).
  - `phontrol browser cdp --port 9222`: loopback-only (`127.0.0.1`) DevTools bridge with `Host`/`Origin` DNS-rebinding defense and idle/shutdown cancellation so Playwright, `agent-browser`, or `chrome://inspect` can drive mobile Chrome over USB-C.
  - `phontrol tunnel add|list|remove|clear`: managed `adb reverse --no-rebind` (with explicit `--allow-wildcard` acknowledgment and `--rebind` opt-in).
- **MCP & CLI Safety:** Expanded `phontrol mcp` to 20 tools (`phontrol_sms_list`, `phontrol_contacts`, `phontrol_browser_open`, `phontrol_browser_text`, `phontrol_browser_eval`), locked arbitrary JS evaluation under the device lock, and sanitized ANSI/C0/C1 terminal control sequences in plain CLI output.

## [0.5.0] - 2026-12-12

### Added — Six Rust-Powered Superpowers & Security Hardening
- **Live Browser Mirror (`phontrol mirror`):** Zero-dependency loopback MJPEG server (`127.0.0.1:8787`) with live `[ref]` SVG overlays (read-only snapshot peek), hover device coordinates, animated agent tap ripples (recorded only while mirror is active, 15s TTL, `0600` permissions), strict `Host` DNS-rebinding defense, `Content-Security-Policy: frame-ancestors 'none'`, bounded concurrency/headers, explicit `--allow-remote` gate for non-loopback binds, and opt-in `--interactive` click-to-tap authenticated via a per-run random control token + exact `Origin` & `Content-Type`.
- **Zero-Token Watchers, Pixel Probes & Visual Regression Diffs (`watch`, `pixel`, `diff-shot`):**
  - `phontrol watch --on-image|--on-text|--on-color --then none|tap|hold:<ms>|key:<name>|popup-dismiss` runs reactive local loops with monotonic deadlines, per-action locking, crop enforcement, and non-granting `dismiss` popup policy.
  - `phontrol pixel <x,y> [--radius N] [--expect #RRGGBB] [--tolerance F]` samples averaged RGB/hex and exits non-zero on color mismatch.
  - `phontrol diff-shot <before> <after> [--out diff.png] [--threshold N] [--crop X,Y,W,H]` computes exact channel-level `mean_diff`, `changed_pixels`, `diff_bbox`, and crimson-highlighted visual diff PNGs with a 40 MP decode budget.
- **Rolling Game Dashcam (`phontrol dashcam`):** Bounded 64 MiB / time-window in-memory ring buffer capturing frames, active vs. frozen pacing (works on Unity/Godot/Vulkan games where `gfxinfo` has 0 frames), Java + native (`DEBUG`/`Fatal signal`) crash attribution with `--stop-on-crash --pkg`, clean output staging, and bounded `ffmpeg` MP4 assembly at true capture framerate.
- **Native ADB TCP Wire Protocol + Tailscale Security (`src/adb.rs`, `src/doctor.rs`):** Direct zero-subprocess `host:devices-l`, `shell,v2` (with strict 1-byte exit-packet verification, `ID_CLOSE_STDIN`, and zero post-dispatch replay), and shell-quoted `exec:` over raw `TcpStream` with monotonic deadlines and 64 MiB output caps across both wire and CLI backends. `phontrol wifi enable --tailscale` strictly inspects `tailscale0` (`100.64.0.0/10`) and reports `adbd` listener exposure (`0.0.0.0:<port>`); `phontrol doctor` audits endpoint security and validates `host:version` hex.
- **Parallel Multi-Phone Fleet (`phontrol fleet status|macro|exec`):** Bounded OS-thread fan-out with physical `device_key` deduplication, strict routing-override & nested-fleet guards, shared-output `{serial}` conflict checks, bounded child output/timeouts, and matching JSON envelope `ok` status.
- **Frictionless Distribution & Opt-In MCP (`install.sh`, `Formula/phontrol.rb`, `phontrol mcp`):**
  - Single-tag-resolved, HTTPS-only, SHA-256-verified, smoke-tested atomic `install.sh` + Homebrew formula.
  - Opt-in zero-extra-dependency stdio JSON-RPC 2.0 MCP server (`phontrol mcp`) exposing 15 tools with strict lifecycle (`initialize` gating), bounded stdio framing, and upfront typed argument validation.

## [0.4.0] - 2026-12-12

### Changed — Full Rust Rewrite (`~3.9 MB` single binary, `~4 ms` startup)
- **Rewrote the entire CLI in Rust** (`edition = "2024"`, MSRV `1.85`, zero Python/venv/runtime dependencies) with 100% feature parity across all 35 commands.
- **Native ADB TCP wire protocol (`src/adb.rs`, `src/u2.rs`):** Direct `127.0.0.1:5037` -> `host:transport:<serial>` -> `tcp:9008` JSON-RPC 2.0 client for fast UI hierarchy dumps and clipboard access, with zero-APK `uiautomator dump` fallback.
- **Native Rust vision (`src/vision.rs`):** Pure-Rust coarse-to-fine Normalized Cross-Correlation (`find-image`) and zero-font-dependency Set-of-Mark `--annotate` / `--grid` / `--crop` overlays.
- **Added `phontrol setup`:** Downloads and SHA-256-verifies the optional MIT-licensed `openatx/uiautomator2` `u2.apk` helper (for `AdbKeyboard` Unicode/emoji IME and fast JSON-RPC) without committing any binary APKs to git.
- **Release binaries & Rust CI:** Switched GitHub Actions to `cargo fmt`, `cargo clippy -D warnings`, `cargo test`, and automated prebuilt release archives (`macos-arm64`, `macos-x86_64`, `linux-x86_64`).

## [0.3.0] - 2026-12-11

### Added
- **Direct Media & Text Sharing (`phontrol share`):** Pushes local media via MediaStore (updating device mtime so overwrites index reliably) and fires `ACTION_SEND` with a verified `content://media/...` URI + `--grant-read-uri-permission` directly to a target package (`--to`), or shares text-only payloads. Checks both stdout and stderr so Android 11 unresolved intents fail cleanly.
- **Set-of-Mark Vision & Template Matching:**
  - `phontrol shot --annotate [--ocr] [--grid] [--grid-step N] [--crop X,Y,W,H]` draws numbered `[ref]` / OCR bounding boxes and device-pixel coordinate grids directly onto screenshots.
  - `phontrol find-image <template.png> [--threshold 0.85] [--crop X,Y,W,H] [--scales 1.0] [--tap] [--long MS]` locates icon/sprite templates using pure-Pillow coarse-to-fine Normalized Cross-Correlation (zero extra dependencies).
- **Visual Transition Waits & Hold Gesture:**
  - `phontrol hold <ref|x,y> [--ms 1000]` dedicated press-and-hold command (also supported in `batch`).
  - `phontrol wait --change [--crop X,Y,W,H]` waits for pixel change from an immediate initial baseline; `--crop` also narrows `--stable-frame` to a specific region (e.g. an export progress bar).
- **Unattended Popup & 2FA Helpers:**
  - `phontrol popup dismiss [--policy allow|deny|dismiss] [--max 3] [--dry-run]` safely handles Android permission controllers and modal nag dialogs without clicking destructive controls or ordinary app-bar buttons.
  - `phontrol otp [--from SENDER] [--pkg PKG] [--since-now] [--timeout 30]` extracts 4–10 digit verification codes from active or incoming notifications while filtering card/account/year/phone noise.
- **Game QA Sessions & Device Condition Simulation:**
  - `phontrol session start|status|stop` bundles `video.mp4`, `vitals.json` (`gfxinfo` + `meminfo` + battery/thermals), dedicated `crash_only` `crashes.json`, `logs.txt`, `last_screen.txt`, `last_screen.png`, and `summary.json` (`ok` / `crash_detected` / `incomplete`).
  - `phontrol net status|wifi|data|offline|online|reset` (with wireless TCP/IP and mDNS TLS ADB safety guard) and `phontrol battery status|set|reset` (zero-root battery mocking).
- **Macro Record & Replay (`phontrol macro start|status|stop|run`):** Records CLI actions into a `batch`-compatible JSON file (up to 100 steps, with truncation and overwrite guards) and replays them with zero LLM turns.
- **Batch v0.3 actions:** Added `hold`, `share`, `find_image` (fail-closed on miss unless `allow_miss: true`), `popup_dismiss`, `net`, `battery`, plus `wait` (`change`, `crop`) and `shot` (`annotate`, `grid`, `crop`).
- **PyPI Trusted Publishing workflow:** Added `.github/workflows/publish.yml` for automated OIDC PyPI releases.

## [0.2.0] - 2026-12-11

### Added
- **Setup & onboarding:** `phontrol doctor` (zero-mutation diagnostics for ADB, device authorization, screen lock, Unicode IME, and OCR backends) and `phontrol skill print|install` (symlink-safe installer for `~/.agents/skills` and `~/.claude/skills`).
- **Turn-savers:**
  - `phontrol tap-text` (single-turn UI + optional OCR text matching with duplicate reconciliation and fail-closed ambiguity handling).
  - `phontrol read-list` (overlap-deduplicated scrollable list reader with pre-swipe foreground checks).
  - `phontrol batch` (upfront-validated JSON step runner under a single per-device lock).
- **General phone automation:** `phontrol notifications`, `phontrol clipboard get|set`, `phontrol rotate`, and `phontrol theme`.
- **Cross-platform OCR:** Automatic `tesseract` CLI fallback (with TSV line grouping and normalized `0..1` confidence) on Linux or macOS machines without `swiftc`, alongside native Apple Vision OCR on macOS.
- **Open-source polish:** GitHub Actions CI across Ubuntu and macOS (Python 3.12–3.14) plus `CONTRIBUTING.md` and `CHANGELOG.md`.

### Changed
- Replaced real device serial in `tests/test_adb.py` with synthetic fixture data.

## [0.1.0] - 2026-12-11

### Added
- Initial Apache-2.0 release of the `phontrol` Android agent CLI: compact `[epoch.n]` screen snapshots, `+`/`-`/`~` diffs, fail-closed ref verification, native macOS Apple Vision OCR, clipboard-free `AdbKeyboard` Unicode/emoji typing, MediaStore `--gallery` push, durable `screenrecord` capture with ISO BMFF validation, multi-process crash/ANR `logcat`, `vitals`, `wait`, `wifi`, `wake`, `stayon`, and raw `shell`.
