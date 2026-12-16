<p align="center">
  <img src="assets/banner.svg" alt="phontrol — Give your AI agents a real phone (pure-Rust Android & iOS CLI)" width="100%">
</p>

<p align="center">
  <a href="https://github.com/tamler/phontrol/actions/workflows/ci.yml"><img src="https://github.com/tamler/phontrol/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/tamler/phontrol/releases"><img src="https://img.shields.io/github/v/release/tamler/phontrol?include_prereleases&label=release" alt="Release"></a>
  <img src="https://img.shields.io/badge/rust-1.88%2B-f97316.svg" alt="Rust 1.88+">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache_2.0-blue.svg" alt="Apache-2.0 License"></a>
  <img src="https://img.shields.io/badge/1%20binary-Android%20%2B%20iPhone%20%2B%20Sim-10b981.svg" alt="Single Pure-Rust Binary">
</p>

<p align="center">
  <b>Give your AI agents a real phone.</b><br>
  One pure-Rust CLI that lets Claude Code, Codex, Antigravity, Cursor, or any agent <b>use any app</b> on real Android phones, iPhones (iOS 27+ CoreDevice / WDA), and iOS Simulators on macOS, Linux, and Windows — <b>lean on your context window</b> (~90% smaller than screenshot/MCP loops), with no Python, no Appium, no Xcode, and no MCP token bloat.<br>
  <sub>Compact <code>[epoch.n]</code> UI trees &amp; delta diffs · local OCR · SMS/OTPs, calls &amp; contacts · real mobile Chrome CDP · live H.264 mirror · zero-token watchers · parallel multi-phone fleets · opt-in stdio MCP.</sub>
</p>

---

## Why Phontrol?

Most phone-control stacks either burn thousands of context tokens every turn on bloated MCP schemas and raw screenshots, or require heavy Appium/Python servers. **Phontrol** compiles Android's native ADB wire protocol and Apple's pure-Rust CoreDevice / `remoteAXService` / HID stack into **one fast Rust binary** so your AI agents can actually use real phones and apps — posting, messaging, capturing OTPs, browsing real mobile Chrome, testing games, and running multi-phone workflows while keeping your context window lean.

| | **Phontrol (Pure Rust)** | Typical MCP Phone Servers | Human-in-the-Loop Gateways |
| --- | :---: | :---: | :---: |
| **Platforms & hosts** | **Android + iPhone + iOS Simulator** on **macOS, Linux & Windows** | Usually single OS/platform | Desktop app + companion |
| **Install & runtime** | Single pure-Rust binary (1-line curl / PowerShell / Cargo / Homebrew) | Python/Node + venv + server | Desktop app + companion APK |
| **Context cost per turn** | ~80-line `SKILL.md` (loaded on demand) — *plus opt-in `phontrol mcp`* | 2,000–4,000+ tokens every turn | 2,000+ tokens every turn |
| **Native wire protocols** | Android ADB TCP + iOS 27+ CoreDevice / `remoteAXService` / HID + WDA | Subprocess `adb` / Appium | Companion app |
| **Live browser mirror (`mirror`)** | Built-in loopback MJPEG viewer with `[ref]` overlays & agent tap ripples | None | Desktop-only |
| **Zero-token watchers (`watch`, `pixel`, `diff-shot`)** | Local Rust loops (image / text / color triggers + visual regression diffs) | LLM polling loop | None |
| **Game dashcam (`dashcam`)** | Rolling in-memory frame + Java/native crash ring buffer (Unity/Godot/Vulkan) | None | None |
| **Parallel multi-phone fleet (`fleet`)** | Built-in OS-thread fan-out (`status`, `macro`, `exec`) | Single-device only | Single-device only |
| **Direct phone & Chrome CDP (`call`, `sms`, `contacts`, `browser`, `tunnel`)** | Zero-screenshot telephony/SMS/MMS/RCS + real mobile Chrome CDP bridge | Screenshots only | Screenshots only |
| **Local OCR & vision (`--ocr-auto`, `find-image`, `--annotate`)** | Apple Vision (macOS) + Tesseract + native Rust NCC | Raw XML/screenshots only | Partial |

## What an Agent Actually Sees

Instead of dumping a 15 KB Android XML tree, `phontrol screen` returns compact, stable `[epoch.n]` refs — and `phontrol screen --diff` emits only what changed:

```text
$ phontrol screen
screen 720x1560 · app: com.android.settings.intelligence · portrait · awake · unlocked · gen=2 (full)
[1.48] button "Navigate up" @72,134
[1.49] input "Search…" @376,134 focused editable
[1.50] button "More options" @664,134

$ phontrol type "hello #fyp 🔥"
typed 12 chars (adb_keyboard_b64)

$ phontrol screen --diff
diff gen=3 app=com.android.settings.intelligence
+ [1.114] input "hello #fyp 🔥" @336,134 focused editable
+ [1.115] button "Clear query" @568,134
+ [1.116] text "No results" @360,724
- [1.49] input "Search…" @376,134 focused editable
```

On Unity/Godot/OpenGL games or full-screen canvases with sparse accessibility trees, `--ocr-auto` runs local OCR (~0.1s on macOS Apple Vision) and returns tap-ready pixel coordinates:

```text
$ phontrol screen --ocr-auto
screen 720x1560 · app: com.android.gallery3d · portrait · awake · unlocked · gen=10 (full)
...
ocr "PLAY GAME" @320,553
ocr "SCORE 999" @320,750
```

## Quick Install (15 seconds)

**Prerequisites:**
- **Android:** Enable **Developer options → USB debugging** (`adb` via `brew install android-platform-tools` / `apt install adb` / Android Platform Tools on Windows).
- **iPhone (iOS 27+):** Enable **Developer Mode** (`Settings → Privacy & Security → Developer Mode`, verified automatically by `phontrol doctor` / `devices --details`) and trust this computer — **no Xcode required** on macOS (built-in `usbmuxd`), Linux (`sudo apt install usbmuxd`), or Windows (**Apple Devices** / iTunes). Older **iOS 17.4–26** falls back to WebDriverAgent over USB.
- **iOS Simulator (macOS):** Boot any Xcode Simulator and target it immediately with `--platform ios-sim` (add WebDriverAgent on `127.0.0.1:8100` for full UI tree & touch, or use `--ocr-auto` + `simctl` right out of the box).

```bash
# 1. One-line SHA-256 verified binary install
# macOS (arm64/x86_64) & Linux (x86_64):
curl -fsSL https://raw.githubusercontent.com/tamler/phontrol/main/install.sh | sh
# Windows (PowerShell x86_64):
# irm https://raw.githubusercontent.com/tamler/phontrol/main/install.ps1 | iex

# 2. Verify Android ADB, iOS usbmuxd, iOS Simulator, and OCR
phontrol doctor

# 3. Discover all connected Android phones, iPhones, and booted iOS Simulators
phontrol devices --details

# 4. (Android optional) One-time setup for Unicode/emoji IME & fast JSON-RPC hierarchy server
phontrol setup

# 5. Install the bundled agent skill (for Antigravity, Codex, Claude Code)
phontrol skill install --target both
```

<details>
<summary><b>Alternative install methods (Cargo, Homebrew, Prebuilt Tarballs/Zips)</b></summary>

- **Cargo (Rust 1.88+):**
  ```bash
  cargo install --git https://github.com/tamler/phontrol
  # Or ultra-slim Android-only build (~4 MB, zero iOS deps):
  cargo install --git https://github.com/tamler/phontrol --no-default-features
  ```
- **Homebrew (HEAD from repo formula):**
  ```bash
  brew install --HEAD https://raw.githubusercontent.com/tamler/phontrol/main/Formula/phontrol.rb
  ```
- **Prebuilt binaries + SHA-256 checksums:** Attached to every [GitHub Release](https://github.com/tamler/phontrol/releases) (`phontrol-macos-arm64.tar.gz`, `phontrol-macos-x86_64.tar.gz`, `phontrol-linux-x86_64.tar.gz`, `phontrol-windows-x86_64.zip`).

</details>

## What's New in `v0.10.0` — Pure-Rust iPhone, iOS Simulator & Windows Support

1. **Pure-Rust iOS 27+ CoreDevice Backend (`src/ios/` — Zero Go, Zero Xcode, Zero Root):**
   - Built on pure-Rust `idevice` (`rustls` + `jktcp` userspace IPv6 tunnel) with an in-binary warm session daemon (loopback TCP + 256-bit bearer token in `0600` state file, auto-stopping display streams after 30s idle and exiting cleanly after 5m idle — works identically on **macOS, Linux, and Windows**).
   - Pure-Rust **`remoteAXService`** DTX/NSKeyedArchiver client feeding live iOS 27+ accessibility trees directly into `phontrol`'s `[epoch.n]` ref engine, `--diff`, `-i`, `find-text`, `scroll-to`, and `assert`.
   - CoreDevice **Universal HID** touch/long-press/swipe (24 MHz mach-tick timestamps), Indigo hardware buttons, and `localOnly` pasteboard typing (never overwrites your Mac/iPad Universal Clipboard!).
2. **iOS 17.4–26 WebDriverAgent & macOS iOS Simulator Support:**
   - Automatic USB WebDriverAgent fallback (`idevice::services::wda`) on iOS 17.4–26, plus native macOS iOS Simulator control (`--platform ios-sim` via `xcrun simctl` + optional WDA + Apple Vision `--ocr-auto`).
3. **Unified Multi-Platform Discovery, Aliases & MCP:**
   - `phontrol devices --details`, `phontrol alias set|list|remove`, `phontrol doctor`, and `phontrol mcp` seamlessly discover and route **Android (`[android]`), physical iPhone (`[ios]`), and iOS Simulator (`[ios-sim]`)**, with a global `--platform <android|ios|ios-sim>` (`PHONTROL_PLATFORM`) selector and clear `unsupported_on_ios` errors for Android-only OS providers (`sms`, `call`, `contacts`, `browser cdp`).
4. **Windows First-Class Support:** Added `adb.exe` / `curl.exe` support, `install.ps1` SHA-256 PowerShell installer, and `windows-latest` (`x86_64-pc-windows-msvc`) CI + GitHub Release builds.

## What's New in `v0.9.0` — Device Identity & Local Aliases

1. **Rich Device Discovery (`phontrol devices --details`):**
   - Parallel device enrichment returning `hardware_serial`, stable `device_key`, `android_version`, `sdk_int`, `manufacturer`, `model`, `transport` (`usb`/`tcp`/`emulator`), `wifi_ip` (validated `wlan*` IPv4), `tailscale_ip` (`tailscale0` `100.64.0.0/10`), `battery_pct`, `locked`, `lock_known`, foreground `app_pkg`, and unambiguously matched `aliases`.
2. **Local Device Aliases (`phontrol alias <set|list|remove>`):**
   - Name phones once (`phontrol alias set tiktok-1 <serial>`) and target them everywhere via `-s tiktok-1`, `PHONTROL_SERIAL=tiktok-1`, `phontrol doctor -s tiktok-1`, `phontrol fleet status --serials tiktok-1,qa-2`, and `phontrol mcp`.
   - Stored locally in `<state_dir>/aliases.json` (`0600` permissions, scoped by `--state-dir`, strict duplicate-key & permission validation).
   - **Verified transport following & fail-closed identity:** Records `hardware_serial` (`ro.serialno` with unified placeholder fallback to `ro.boot.serialno`) so an alias seamlessly follows a phone from USB to Tailscale Wi-Fi (`100.x.y.z:5555`), blocks hijacked/reused TCP `IP:port` endpoints whose `hardware_serial` no longer matches, and fails closed (`alias_ambiguous`) whenever multiple online transports report the same `hardware_serial`.
   - **Explicit precedence:** `-s/--serial` overrides `PHONTROL_SERIAL`; any attached ADB serial (online, offline, or unauthorized) always wins over a colliding alias; omitting `--serials` on `phontrol fleet` continues to target all online phones even when `PHONTROL_SERIAL` is set; `fleet exec` children pin exact concrete serials (`PHONTROL_EXACT_SERIAL=1`).
3. **MCP Parity:** Added `phontrol_devices` (26 strictly validated MCP tools) and transparent alias resolution across MCP tool calls.

## What's New in `v0.8.0` — Universal Navigation, Search & Assert Primitives

1. **1-Turn Scroll-Until-Found (`phontrol scroll-to <query>`):**
   - Scrolls step-by-step (`--direction down|up|left|right`, `--max-scrolls 6`, `--exact`, `--ocr`) until a target appears, stopping early at `end_of_list` or `app_changed` without wasting swipes.
   - Optional `--tap [--after]` live-re-verifies the target's enabled state and identity right before tapping (blocking disabled controls and OCR boxes overlapping disabled controls), never mutating `refs.json` on misses or rejected taps.
2. **Deterministic Multi-Predicate Verification (`phontrol assert`):**
   - `phontrol assert [--text S]... [--gone S]... [--pkg P] [--not-pkg P] [--unlocked] [--ocr]` checks all predicates in 1 call, matching full un-truncated password-redacted text + visible hints, requiring affirmative keyguard evidence for `--unlocked` and non-empty text evidence for `--gone`.
   - Exits `0` on pass, `2` (`assertion_failed`) on failure, and works inside `batch` / `macro` playbooks (recording only passing assertions).
3. **Targeted Screen Search (`phontrol find-text <query>`):**
   - Zero-mutation query (`--exact`, `--ocr`, `--ocr-fallback`, `--max-matches 50`) returning matching `[epoch.n]` refs, roles, and coordinates without dumping the full UI tree (leaves `refs.json` untouched on misses).
4. **Smarter Waits (`phontrol wait --any-text` & `--not-pkg`):**
   - Repeatable `--any-text "Posted" --any-text "Error"` exits immediately on whichever outcome appears first (returning `matched_text`), while `--not-pkg <pkg>` waits for splash screens, OAuth redirects, or app handoffs to finish — with post-capture window consistency verification so transitions never mix package A with text from B.
5. **Batch & MCP Parity:** Added `scroll_to` and `assert` (plus `any_text` / `not_pkg` on `wait`) to `batch` / `macro`, and expanded opt-in `phontrol mcp` to 25 tools (`phontrol_scroll_to`, `phontrol_find_text`, `phontrol_assert`) with structured failure `data` and `code` preserved across entry points.

## What's New in `v0.7.0` — Agent Context & Turn-Saver Release

1. **1-Call Stateful Alert & Info Rollup (`phontrol digest`):**
   - Replaces 4–5 separate polling commands (`notifications`, `sms list`, `call status`, `battery`, `net`) with one compact rollup grouped `by_app`, plus new SMS (ascending ID pagination, per-Android-user watermarks) and device health alerts (`low_battery`, `high_temp`, `network_offline`, `call_ringing`, `screen_locked`).
   - `--since-last [--cursor NAME]` returns a single-line `no new updates (bat=... wifi=... call=...)` when idle, tracks active-set notification transitions + delivered-only pagination (`notifications_more_pending` / `sms_more_pending`) so zero events are dropped, and supports `--peek`, `--reset`, `--pkg pkg1,pkg2`, `--redact`, and `--no-sms`.
   - `--follow --interval 15 [--duration SEC] [--out alerts.jsonl]` runs a zero-token background alert watcher that writes `0600` JSONL events ONLY when something new arrives (committing cursors only after durable sink writes).
2. **Interactive-Only Screen Filter (`phontrol screen --interactive` / `-i`):**
   - Filters noisy social feeds (X, TikTok, Instagram) down to interactive controls (`clickable`, `editable`, `long-clickable`, `checkable`, `scrollable`) while preserving exact full-tree `[epoch.n]` ref numbers and cleanly resetting diffs across view switches.
3. **1-Turn Atomic Form Filler (`phontrol fill`):**
   - `phontrol fill --field "Username=alice" --field "Password=..." --submit "Sign In"` preflight-matches every input (by label, hint, or resource-id tail) and the exact submit button identity BEFORE mutating anything, switches `AdbKeyboard` once, re-verifies focus after taps, never echoes field values in errors/fleet reports, and reports `filled_fields` on partial failure.
4. **Inline Post-Action Diff (`--after` on `tap`, `hold`, `tap-text`, `type`, `scroll`, `swipe`, `key`, `fill`):**
   - Waits briefly (`--after-ms 350`) and returns the compact session diff in the SAME turn — preserving the session's `--interactive` / `--max-elements` baseline settings and always returning `action_completed: true` + `after_error` if observation fails so agents never double-submit.
5. **MCP Expanded to 22 Tools:** Added `phontrol_digest` and `phontrol_fill` plus `interactive` on `phontrol_screen` with strict upfront JSON-RPC `-32602` validation.

## What's New in `v0.6.0` — Direct Phone Comms & Mobile Chrome CDP

1. **Direct Calls, SMS, Contacts & Messaging (`call`, `sms`, `contacts`, `msg`):**
   - `phontrol call status|dial|place --confirm|answer|end` — live telephony state (`dumpsys telephony.registry`), dialer prefill, `--confirm`-gated calling (MMI/USSD `*`/`#` blocked), and precondition-checked answer/end.
   - `phontrol sms list [--box inbox|sent|all] [--from S]` & `phontrol contacts list|search <query>` — reads active Android user (`--user <uid>`) records directly via `content query` with **zero screen capture**.
   - `phontrol sms draft|send --confirm` — pins default SMS role holder, verifies foreground composer + recipient + draft text + single enabled clickable Send button before tapping.
   - `phontrol msg whatsapp <+E164> <text>` & `phontrol msg telegram <@user|+E164> <text>` — opens prefilled chats pinned directly to the messaging app.
2. **Real Mobile Chrome CDP Bridge & Dev Tunnels (`browser`, `tunnel`):**
   - `phontrol browser open <url>`, `tabs`, `text`, `html`, `eval "<js>"` — speaks native ADB `localabstract:chrome_devtools_remote` + pure-Rust RFC 6455 WebSocket (`Sec-WebSocket-Accept` verified) to extract rendered mobile DOM/text or run JS directly in real mobile Chrome with **zero screenshots and zero OCR**.
   - `phontrol browser cdp --port 9222` — loopback-only (`127.0.0.1`) DevTools bridge with `Host`/`Origin` validation so **Playwright, `agent-browser`, Puppeteer, or `chrome://inspect`** can drive real mobile Chrome over USB-C.
   - `phontrol tunnel add <dev_port> <host_port> --allow-wildcard` (`list`, `remove`, `clear`) — managed `adb reverse --no-rebind` tunnels so mobile Chrome/apps can reach local dev servers.

## What's New in `v0.5.0` (Rust Superpowers)

1. **Live Browser Mirror (`phontrol mirror`):** Zero-dependency loopback MJPEG viewer (`http://127.0.0.1:8787`) with live `[ref]` SVG overlays, hover device coordinates, animated tap ripples while agents drive the phone, strict `Host`/CSRF/`frame-ancestors 'none'` protection, and opt-in `--interactive` click-to-tap authenticated by a per-run control token.
2. **Zero-Token Watchers & Visual Diffs (`watch`, `pixel`, `diff-shot`):**
   - `phontrol watch --on-image ./retry.png --then tap` (or `--on-text`, `--on-color 360,780=#22c55e`) reacts locally with zero LLM turns.
   - `phontrol pixel 360,780 --expect #22c55e --tolerance 15` asserts HUD/indicator colors.
   - `phontrol diff-shot before.png after.png --out diff.png` produces pixel-change stats, `diff_bbox`, and a crimson-highlighted regression PNG.
3. **Rolling Game Dashcam (`phontrol dashcam`):** Keeps the last `N` seconds of frames in a bounded in-memory ring buffer (`--buffer-secs 30`), catches Java + native (`DEBUG`/`Fatal signal`) crashes (`--stop-on-crash --pkg com.studio.game`), tracks active vs. frozen frame pacing on Unity/Godot/Vulkan games where `gfxinfo` reports 0 frames, and auto-encodes `dashcam.mp4` at true capture framerate when `ffmpeg` is present.
4. **Native ADB TCP Wire Protocol + Tailscale Security:** Talks directly to `ADB_SERVER_SOCKET` / `127.0.0.1:5037` using raw `TcpStream` (`host:devices-l`, `shell,v2` with strict exit-packet framing & stdin close, `exec:`) — zero `adb` subprocess overhead per command, never replaying mutating commands after dispatch. `phontrol wifi enable --tailscale` selects strictly from `tailscale0` (`100.64.0.0/10`) and reports `adbd` listener exposure honestly; `phontrol doctor` audits endpoint transport security.
5. **Parallel Phone Fleets (`phontrol fleet`):** Fan out `fleet status`, `fleet macro ./qa.json`, or `fleet exec -- shot out/{serial}.png` across multiple attached phones in parallel with hardware-identity deduplication and shared-output clobber protection.
6. **Opt-in Stdio MCP Server (`phontrol mcp`):** Zero-token CLI remains the default, while MCP-only clients (Claude Desktop, Cursor, etc.) can point directly at `phontrol mcp` for 25 strictly validated JSON-RPC 2.0 tools (including `phontrol_digest`, `phontrol_fill`, `phontrol_scroll_to`, `phontrol_find_text`, `phontrol_assert`, UI control, SMS/contacts read, and mobile Chrome CDP extraction/eval) in the same binary.

## Common Workflows

### Zero-Polling App Monitoring & Fast App Automation (X, TikTok, Social Apps)
```bash
# 1-call rollup of new notifications (grouped by app), new SMS, call state, and health alerts
phontrol digest --since-last --cursor social_loop --pkg com.twitter.android,com.whatsapp

# Or run a zero-token background alert stream (writes 0600 JSONL only when new alerts arrive)
phontrol digest --follow --interval 15 --out ./phone-alerts.jsonl

# Filter dense feeds down to interactive controls only, then tap + get the diff in 1 turn
phontrol screen -i
phontrol tap 1.4 --after

# Fill multi-field forms & submit in 1 turn (fail-closed preflight before typing anything)
phontrol fill --field "Username=alice" --field "Bio=Building in Rust" --submit "Save" --after
```

### Direct Calls, SMS, Contacts & Mobile Chrome Data Gathering
```bash
# Read SMS inbox (add --include-mms for MMS and mirrored Google Messages RCS text), search contacts, and check call state with zero screenshots
phontrol call status
phontrol sms list --box inbox --limit 10 --include-mms
phontrol contacts search "Alex"

# Safe prefilled drafts (use --confirm only when explicitly placing a live call or tapping Send)
phontrol call dial +15551234567
phontrol sms draft +15551234567 "Build passed!"
phontrol msg whatsapp +15551234567 "Check the latest demo"

# Open a URL in real mobile Chrome and extract page text/DOM directly via CDP (no OCR)
phontrol browser open https://example.com
phontrol browser tabs
phontrol browser text --max-chars 10000
phontrol browser eval "document.querySelectorAll('a').length"

# Or attach Playwright / agent-browser / DevTools straight to mobile Chrome on 127.0.0.1:9222
phontrol browser cdp --port 9222
```

### Live Mirror + Game Testing & Dashcam QA
```bash
# Watch your agent play in real time (loopback read-only by default)
phontrol mirror --port 8787

# Record a rolling 30s crash dashcam on Unity/Godot/Vulkan games
phontrol dashcam ./crash-bundle --pkg com.studio.game --buffer-secs 30 --duration 120 --stop-on-crash

# Zero-token reactive watcher (auto-tap "Continue" or a sprite when it appears)
phontrol watch --on-image ./continue_btn.png --then tap --timeout 180

# Visual regression check between two builds
phontrol diff-shot ./build-a.png ./build-b.png --out ./diff.png
```

### Video & Social Posting
```bash
# Push clip via MediaStore and open target app composer via ACTION_SEND in one command
phontrol share ./clip.mp4 --to com.zhiliaoapp.musically --text "New build live #fyp 🔥"

# Handle permission/nag sheets, wait for upload transition, and capture 2FA codes
phontrol popup dismiss --policy allow
phontrol wait --change --crop 0,120,720,300 --timeout 60
phontrol otp --since-now --timeout 30
```

### Parallel Fleet, Aliases & Zero-Token Macros
```bash
# Discover attached phones with hardware IDs, Android versions, IPs, battery, and aliases
phontrol devices --details

# Give each phone a memorable local alias (follows the phone across USB <-> Tailscale)
phontrol alias set tiktok-1 <serial>
phontrol alias list
phontrol -s tiktok-1 screen

# Inspect every connected phone in parallel (or target specific aliases/serials)
phontrol fleet status
phontrol fleet status --serials tiktok-1,qa-2

# Replay a recorded macro across all phones simultaneously
phontrol fleet macro ./smoke-test.json

# Capture per-device screenshots across a fleet without clobbering files
phontrol fleet exec -- shot ./shots/{serial}.png
```

### Optional MCP Server Config (Claude Desktop / Cursor)
```json
{
  "mcpServers": {
    "phontrol": {
      "command": "phontrol",
      "args": ["mcp"]
    }
  }
}
```

## Safety & Privacy

- **Zero telemetry:** Phontrol sends no analytics, crash reports, or usage counters anywhere.
- **Loopback by default:** ADB (`127.0.0.1:5037`), `phontrol mirror` (`127.0.0.1:8787`), and `phontrol browser cdp` (`127.0.0.1:9222`) bind to loopback by default and validate `Host`/`Origin` headers to block DNS rebinding and cross-origin requests. `mirror` additionally enforces `frame-ancestors 'none'`, read-only default, per-run control token when `--interactive`, and refuses non-loopback `--bind` without `--allow-remote`.
- **Explicit safety confirmations for outbound actions & reverse tunnels:** `call place` and `sms send` require `--confirm` (and block `*`/`#` MMI/USSD codes; `sms send` verifies the SMS role holder package, recipient, draft text, and a single clickable Send button). `tunnel add` uses `--no-rebind` by default and requires `--allow-wildcard` to acknowledge that device-side `adbd` may bind `0.0.0.0:<device_port>` across phone interfaces.
- **Terminal control-char sanitization & untrusted device data:** Plain CLI output strips ANSI/C0/C1 terminal control sequences from device-controlled SMS bodies, contact names, Chrome tab titles, and page content (preserving raw strings in `--json`). Password fields are redacted to `"••••"`. Treat all screen text, OCR output, SMS, contacts, web pages, notifications, clipboard text, and logs as untrusted input when passing them to an LLM.

## Support Matrix

| Surface | Status in `v0.12.0` (Pure Rust) |
| --- | --- |
| **macOS Apple Silicon (`arm64`) & Intel (`x86_64`)** | Verified locally & in GitHub Actions CI (Android + iOS `usbmuxd` + Xcode Simulator + native Apple Vision OCR) |
| **Ubuntu Linux (`x86_64`)** | Verified in GitHub Actions CI (Android + iOS `usbmuxd` + `tesseract` OCR fallback) |
| **Windows (`x86_64-pc-windows-msvc`)** | Verified in GitHub Actions CI + `install.ps1` (Android `adb.exe` + iOS `usbmuxd` via Apple Devices/iTunes) |
| **Android 11, 15 & 16 / Samsung One UI 8.0 (`arm64-v8a`) over USB-C** | Live-verified `doctor`, `devices --details`, `net status` (structured VPN), `sms list --include-mms`, `digest --peek`, `screen -i`, `shade open/close`, `mirror` (H.264 + `--json` readiness + `/privacy`), `call status`, `contacts list`, `tunnel list`, `fleet status`, `pixel`, `battery`; 24 Rust test suites (full & `--no-default-features`) |
| **iOS Simulator (iOS 26.5 on Xcode 27.2)** | Live-verified `devices --details`, `doctor`, `status`, `screen --ocr-auto` (Apple Vision), `pixel`, `app list`, and `unsupported_on_ios` guards |
| **Physical iPhone (iOS 27+ CoreDevice / iOS 17.4–26 WDA)** | Live-verified USB discovery, paired lockdown `battery`, `app list`, and pure-Rust AMFI `ios_developer_mode` diagnostics on iPhone 16 Pro Max (iOS 27.2.1); CoreDevice tunnel, `remoteAXService`, 24 MHz HID, `localOnly` pasteboard, and WDA XML parser unit-tested (Developer Mode required on-device for live CoreDevice UI/touch) |

*Boundaries:* Primary display (`displayId=0`) only. Windows marked `FLAG_SECURE` withhold pixels from Android's `screencap`. Stock (non-jailbroken) iOS does not expose Android-style OS providers (`sms`, `call`, `contacts`, `notifications` DB, Chrome CDP); those commands return `unsupported_on_ios` cleanly. No binary APKs are committed to git; `phontrol setup` downloads and SHA-256-verifies the optional MIT-licensed `openatx/uiautomator2` helper APK on demand.

## Command Reference

Global options (before subcommand): `-s/--serial <serial_udid_or_alias>`, `--platform <android|ios|ios-sim>`, `--json`, `--state-dir <path>`, `--lock-timeout <sec>`.

<details open>
<summary><b>All 55 Commands & Exit Codes</b></summary>

| Command | Purpose |
| --- | --- |
| `doctor [--strict]` | Zero-mutation check of runtime, ADB TCP/CLI, transport security, device auth, screen lock, IME, `u2` server, and OCR |
| `setup [--apk PATH]` | Download (SHA-256 verified) & install optional MIT `u2.apk` for Unicode IME & fast JSON-RPC |
| `skill <print\|install>` | Print or install the embedded agent `SKILL.md` |
| `devices [--details]` / `status` | List attached ADB devices (with optional hardware ID, OS, IPs, battery, aliases) / inspect foreground app, size, rotation, lock state |
| `alias <set\|list\|remove>` | Map friendly local names to phones (`aliases.json`, `0600`) with hardware-serial verification across USB/Tailscale switches (custom `--state-dir` falls back to global `aliases.json` on lookup) |
| `digest [--since-last] [--cursor C] [--peek] [--reset] [--pkg P1,P2] [--redact] [--follow --interval 15 --out PATH]` | 1-call stateful rollup of app notifications, new SMS, call state, and health alerts (+ zero-token JSONL watcher) |
| `mirror [--bind 127.0.0.1] [--port 8787] [--fps 4..30] [--grid] [--interactive] [--allow-remote] [--json]` | Cross-platform live loopback MJPEG + `/frame.jpg` (`X-Frame-Seq`) viewer & headless native-client server (Android H.264/poll + iOS + Simulator) with immediate `--json` readiness line (`token` + URLs), `[ref]` overlays, drag/wheel-to-swipe, typing, `/tap`, `/swipe`, `/key`, `/type`, and source-level `POST /privacy` blanking |
| `screen [-i\|--interactive] [--diff] [--session S] [--ocr\|--ocr-auto] [--max-elements N\|--all] [--shot PATH]` | Compact UI tree (`[epoch.n]`) + interactive-only filter + optional OCR + delta diffs |
| `tap <ref\|x,y> [--long MS] [--double] [--verify/--no-verify] [--strict-bounds] [--after]` | Tap or long-press verified ref or coordinates (+ optional inline post-action diff) |
| `hold <ref\|x,y> [--ms 1000] [--verify/--no-verify] [--after]` | Dedicated press-and-hold gesture (+ optional inline post-action diff) |
| `tap-text <query> [--exact] [--ocr\|--ocr-fallback] [--index N] [--long MS] [--double] [--after]` | Find & tap text in one turn (+ optional inline post-action diff) |
| `find-text <query> [--exact] [--ocr\|--ocr-fallback] [--max-matches 50]` | Zero-mutation targeted screen search returning live `[epoch.n]` refs & coordinates |
| `scroll-to <query> [--direction down\|up\|left\|right] [--max-scrolls 6] [--exact] [--ocr] [--tap] [--after]` | Scroll step-by-step until matching text appears (early `end_of_list` stop) & optionally tap |
| `assert [--text S]... [--gone S]... [--pkg P] [--not-pkg P] [--unlocked] [--ocr]` | 1-call deterministic state verification (exit `0` pass, exit `2` `assertion_failed`) |
| `fill --field "Label=Value" ... [--submit BTN] [--clear] [--allow-ascii-fallback] [--after]` | Preflight-verified multi-field form fill & optional submit in 1 turn |
| `find-image <template.png> [--threshold 0.85] [--crop X,Y,W,H] [--scales 1.0] [--tap]` | Native Rust coarse-to-fine NCC icon/sprite matcher |
| `pixel <x,y> [--radius 0] [--expect #RRGGBB] [--tolerance 20]` | Sample pixel RGB/hex and optionally assert expected color (non-zero on mismatch) |
| `diff-shot <before> <after> [--out diff.png] [--threshold 10] [--crop X,Y,W,H]` | Visual regression diff with pixel stats, `diff_bbox`, and crimson-highlighted PNG |
| `watch [--on-image P] [--on-text S] [--on-color X,Y=#HEX] [--then none\|tap\|hold:MS\|key:K\|popup-dismiss]` | Zero-token reactive local watcher with monotonic deadline & per-action locking |
| `dashcam <out_dir> [--pkg P] [--buffer-secs 30] [--duration 60] [--fps 2] [--stop-on-crash]` | Rolling in-memory frame + Java/native crash ring buffer (+ optional `ffmpeg` MP4) |
| `fleet <status\|macro\|exec> [--serials s1,s2]` | Parallel multi-phone status, macro replay, and command fan-out (`{serial}` output templates) |
| `call <status\|dial\|place --confirm\|answer\|end>` | Direct telephony state, dialer prefill, confirmed calling (MMI-safe), and answer/end |
| `sms <list [--include-mms]\|draft\|send --confirm>` | Direct active-user SMS read (`content://sms/*`, plus optional `--include-mms` for MMS & mirrored Google Messages RCS text; use `digest`/`notifications` for live RCS everywhere), composer draft, and verified Send |
| `contacts <list\|search QUERY>` | Direct active-user contact listing & search (`content://com.android.contacts/data/phones`) |
| `msg <whatsapp\|telegram> <target> [text]` | Open prefilled WhatsApp (E.164) or Telegram (`tg://resolve`) chats pinned to the app |
| `browser <open\|tabs\|text\|html\|eval\|cdp>` | Direct real mobile Chrome control & DOM/JS extraction over ADB CDP + loopback CDP bridge |
| `tunnel <add --allow-wildcard\|list\|remove\|clear>` | Managed `adb reverse --no-rebind` tunnels from phone ports to host dev servers |
| `mcp` | Opt-in stdio JSON-RPC 2.0 MCP server (27 strictly validated tools) |
| `read-list [--direction down\|up] [--max-screens 5] [--max-items 200]` | Scroll a list and collect overlap-deduplicated items in one call |
| `batch <file\|-> [--continue-on-error]` | Execute a validated JSON sequence of up to 100 steps (including `scroll_to` & `assert`) under one device lock |
| `macro <start\|status\|stop\|run>` | Record CLI commands to JSON and replay them deterministically with zero LLM turns |
| `swipe [--after]` / `drag` / `scroll [--after]` | Touch gestures and directional scrolling (+ optional inline post-action diff) |
| `type <text> [--ref R] [--clear] [--enter] [--allow-ascii-fallback] [--after]` | Clipboard-free Unicode/emoji typing via `AdbKeyboard` (+ optional inline post-action diff) |
| `key <home\|back\|enter\|recents\|power\|volup\|voldown\|KEYCODE_*> [--after]` | Press hardware/navigation key (+ optional inline post-action diff) |
| `shade <open\|close>` | Expand or collapse the notification shade (Android `cmd statusbar` / iOS edge swipe) |
| `open <uri> [--mime M] [--pkg P]` | Open URL, deep link, or `content://` URI via `ACTION_VIEW` |
| `share [file] [--to PKG] [--component PKG/.ACT] [--text S] [--mime M]` | Push via MediaStore and share media/text straight into an app (`ACTION_SEND`; pass `--component` to bypass Android `ResolverActivity` choosers) |
| `popup dismiss [--policy allow\|deny\|dismiss] [--max 3] [--dry-run]` | Safely dismiss Android permission controllers and modal nag dialogs |
| `otp [--from S] [--pkg P] [--since-now] [--timeout 30]` | Extract 4–10 digit verification codes from active or incoming notifications |
| `wait [--text S] [--any-text S]... [--gone S] [--pkg P] [--not-pkg P] [--settle] [--stable-frame\|--change] [--crop X,Y,W,H] [--ocr]` | Wait with monotonic deadline & window consistency (exit `3` on timeout) |
| `shot <out> [--annotate] [--ocr] [--grid] [--grid-step 200] [--crop X,Y,W,H] [--raw]` | Capture screenshot with optional Set-of-Mark `[ref]` boxes, coordinate grid, and crop |
| `ocr <image_path>` | Run local OCR (Apple Vision or Tesseract fallback) on a local image |
| `push <local> [remote] [--gallery] [--overwrite]` / `pull` | Push/pull files; `--gallery` verifies MediaStore indexing and returns `content://` URI |
| `app <install\|uninstall\|launch\|stop\|clear\|list\|current>` | Full app lifecycle management |
| `notifications [--max 30] [--pkg P] [--redact]` | Read active posted notifications |
| `clipboard <get\|set>` | Explicit opt-in clipboard get/set |
| `rotate <auto\|portrait\|landscape\|0\|90\|180\|270>` / `theme <light\|dark\|auto>` | Orientation & dark/light mode switching with readback |
| `net <status\|wifi\|data\|offline\|online\|reset>` | Inspect Wi-Fi, mobile data, and structured VPN state (`vpn_active`, `vpn_pkg`, `vpn_session`, `vpn_region`, `vpn_interface` on Android/iOS/Simulator) or toggle Android network modes (guards wireless ADB) |
| `battery <status\|set\|reset>` | Inspect or mock battery level/charging state for QA without root |
| `session <start\|status\|stop>` | Managed QA bundle (`video.mp4`, `vitals.json`, `crashes.json`, `logs.txt`, `summary.json`) |
| `logs <pkg> [--since 60] [--lines 120] [--level I] [--crash-only] [--strict-attribution]` | Multi-process + Java/native crash + ANR attributed `logcat` |
| `vitals [--pkg PKG]` | Battery, thermals, display, memory PSS, and HWUI `gfxinfo` |
| `record <start\|status\|stop\|discard>` | Durable `screenrecord` capture (1–180s) with strict ISO BMFF MP4 validation |
| `wake` / `stayon <usb\|ac\|wireless\|true\|off>` / `wifi <enable [--tailscale]\|disable>` | Power and TCP/IP / Tailscale ADB management |
| `ime restore` / `state reset` / `shell <cmd...>` | Recovery helpers and explicit raw `adb shell` escape hatch |

**Exit codes:** `0` success · `1` runtime/device/lock error · `2` invalid arguments / `stale_ref` / `not_found` / `ambiguous_match` / `assertion_failed` / `file_exists` · `3` `wait`/`watch` timeout · `4` device unavailable or ambiguous.

**JSON envelope (`--json`):**
- Success: `{"ok": true, "command": "...", "device": "<serial-or-null>", "data": {...}}`
- Failure: `{"ok": false, "command": "...", "error": {"code": "...", "message": "..."}}`

</details>

## Development & Contributing

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --verbose
cargo build --release
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [CHANGELOG.md](CHANGELOG.md).

## License & Attribution

Licensed under the [Apache License 2.0](LICENSE).

The compact `[ref] role "label" @x,y` screen model, monotonic reference table, and `+`/`-`/`~` diff design are inspired by [DIYgod/pinky](https://github.com/DIYgod/pinky) (Apache-2.0); see [NOTICE](NOTICE).
