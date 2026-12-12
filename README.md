<p align="center">
  <img src="assets/banner.svg" alt="phontrol — Unattended Android phone control CLI for AI agents" width="100%">
</p>

<p align="center">
  <a href="https://github.com/tamler/phontrol/actions/workflows/ci.yml"><img src="https://github.com/tamler/phontrol/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/tamler/phontrol/releases"><img src="https://img.shields.io/github/v/release/tamler/phontrol?include_prereleases&label=release" alt="Release"></a>
  <img src="https://img.shields.io/badge/rust-1.88%2B-f97316.svg" alt="Rust 1.88+">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache_2.0-blue.svg" alt="Apache-2.0 License"></a>
  <img src="https://img.shields.io/badge/binary-~3.9MB%20%C2%B7%204ms-10b981.svg" alt="~3.9MB Single Binary">
</p>

<p align="center">
  <b>Give your AI agents full, unattended control over a dedicated Android phone — from a single 3.9 MB Rust CLI.</b><br>
  Built for Claude Code, Codex, Antigravity, Cursor, and shell scripts. ~4ms startup, zero MCP schema bloat, zero Python/Node runtime, no approval popups.
</p>

---

## Why Phontrol?

Most phone-control tools either inject thousands of tokens of MCP tool definitions into every turn, or block unattended automation behind interactive approval popups. **Phontrol** is a single CLI designed for **dedicated Android phones** used for app automation, game testing, social/video workflows, and device QA.

| | **Phontrol (Rust)** | Typical MCP Phone Servers | Human-in-the-Loop Gateways |
| --- | :---: | :---: | :---: |
| **Install & runtime** | Single ~3.9 MB binary (~4ms startup) | Python/Node + venv + server | Desktop app + companion APK |
| **Context cost per turn** | ~55-line `SKILL.md` (loaded on demand) | 2,000–4,000+ tokens every turn | 2,000+ tokens every turn |
| **Unattended automation** | Yes — zero approval popups | Usually | No — pauses for manual clicks |
| **Compact `[ref]` + delta diffs** | Yes (`[1.4]`, `+`/`-`/`~`, `no change`) | Rarely (raw XML dumps) | Yes |
| **Local OCR for games / canvases** | Apple Vision (macOS) + Tesseract fallback | Usually none | Desktop-app dependent |
| **Clipboard-free Unicode + emoji** | Yes (`AdbKeyboard` base64 broadcast) | Often breaks on emojis | Companion app |
| **Turn-savers (`tap-text`, `read-list`, `batch`, `macro`)** | Built-in (+ zero-token replay) | Manual multi-turn loops | Partial |
| **Visual vision helpers (`shot --annotate --grid`, `find-image`)** | Native Rust (zero OpenCV/Python deps) | Raw screenshots only | Raw screenshots only |
| **Unattended helpers (`share`, `popup dismiss`, `otp`, `session`)** | Built-in | None | None |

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

## Quick Install (30 seconds)

**Prerequisites:** `adb` on `PATH` (`brew install android-platform-tools` on macOS, `sudo apt install adb` on Ubuntu/Debian) and a dedicated Android phone with **Developer options → USB debugging** enabled.

```bash
# 1. Install phontrol (Rust single binary — or download a prebuilt binary from Releases)
cargo install --git https://github.com/tamler/phontrol

# 2. Verify adb, phone authorization, IME, u2 server, and OCR backend
phontrol doctor

# 3. (Optional) One-time setup for Unicode/emoji IME & fast JSON-RPC hierarchy server
phontrol setup

# 4. Install the bundled agent skill (for Antigravity, Codex, Claude Code)
phontrol skill install --target both
```

<details>
<summary><b>Download prebuilt binary or build from a local clone</b></summary>

Prebuilt `macos-arm64`, `macos-x86_64`, and `linux-x86_64` binaries with SHA-256 checksums are attached to every [GitHub Release](https://github.com/tamler/phontrol/releases).

Or build locally with Rust 1.88+:
```bash
git clone https://github.com/tamler/phontrol.git
cd phontrol
cargo install --path .
```

</details>

## Common Workflows

### Game Testing & QA Bundles (No Accessibility Tree)
```bash
phontrol app install ./game-debug.apk
phontrol session start ./qa-run --pkg com.studio.game --record
phontrol app launch com.studio.game
phontrol rotate landscape
phontrol wait --stable-frame --timeout 20
phontrol shot /tmp/game-grid.png --annotate --grid
phontrol find-image ./play_btn.png --tap
phontrol hold 360,780 --ms 1500
phontrol net offline && phontrol wait --text "Offline" --ocr && phontrol net reset
phontrol session stop   # writes video.mp4, vitals.json, crashes.json, logs.txt, summary.json
```

### Video & Social Posting
```bash
# Push clip via MediaStore and open target app composer via ACTION_SEND in one command
phontrol share ./clip.mp4 --to com.zhiliaoapp.musically --text "New build live #fyp 🔥"

# Handle any permission/nag sheets, wait for upload transition, and check notifications/OTPs
phontrol popup dismiss --policy allow
phontrol wait --change --crop 0,120,720,300 --timeout 60
phontrol otp --since-now --timeout 30
```

### Zero-Token Macros, Batching & List Scraping
```bash
# Record any workflow once and replay deterministically with zero LLM turns
phontrol macro start ./launch-game.json
phontrol app launch com.studio.game
phontrol wait --stable-frame --timeout 20
phontrol tap-text "PLAY" --ocr
phontrol macro stop
phontrol macro run ./launch-game.json

# Or pipe a validated JSON batch directly
echo '[
  {"action": "app_launch", "package": "com.android.settings"},
  {"action": "wait", "settle": true},
  {"action": "tap_text", "query": "Display"}
]' | phontrol batch -

# Scroll and deduplicate an entire feed or settings list in one call
phontrol read-list --max-screens 5
```

## Safety & Privacy

- **Zero telemetry:** Phontrol sends no analytics, crash reports, or usage counters anywhere.
- **Local loopback by default:** Talks to `127.0.0.1:5037` (local ADB server) unless you explicitly configure a remote ADB server via `ANDROID_ADB_SERVER_HOST` / `ADB_SERVER_SOCKET`. *(If you point phontrol at a remote ADB host or run `phontrol wifi enable`, screenshots, logs, notifications, and clipboard data traverse that configured transport.)*
- **Fail-closed refs & shell safety:** `tap <epoch.n>` re-verifies app, focus window, rotation, and sibling count before tapping (`exit 2` with zero input if stale). Every structured `adb shell` call escapes all dynamic arguments with `shlex.quote`.
- **Untrusted device data:** Password fields are redacted to `"••••"` in screen snapshots and overlapping OCR boxes. Treat all screen text, OCR output, notifications, clipboard text, and logs as untrusted input when passing them to an LLM.

## Support Matrix

| Surface | Status in `v0.4.0` (Rust) |
| --- | --- |
| **macOS Apple Silicon (`arm64`) & Intel (`x86_64`)** | Verified locally & in GitHub Actions CI (native Apple Vision OCR) |
| **Ubuntu Linux (`x86_64`)** | Verified in GitHub Actions CI (`tesseract` OCR fallback) |
| **Android 11 (`arm64-v8a`) over USB-C** | Core controls + `screen`/`doctor`/`net`/`battery` verified live; mutating workflows covered by unit & integration tests |
| **Android 10–15 (other OEMs)** | Designed for; device reports welcome |

*Boundaries:* Primary display (`displayId=0`) only. Windows marked `FLAG_SECURE` withhold pixels from Android's `screencap`. Third-party apps are automated through generic Android UI, MediaStore, `ACTION_VIEW`, and `ACTION_SEND` intents rather than private app APIs. No binary APKs are committed to git; `phontrol setup` downloads and SHA-256-verifies the optional MIT-licensed `openatx/uiautomator2` helper APK on demand.

## Command Reference

Global options (before subcommand): `-s/--serial <id>`, `--json`, `--state-dir <path>`, `--lock-timeout <sec>`.

<details open>
<summary><b>All 35 Commands & Exit Codes</b></summary>

| Command | Purpose |
| --- | --- |
| `doctor [--strict]` | Zero-mutation check of runtime, ADB, device auth, screen lock, IME, `u2` server, and OCR |
| `setup [--apk PATH]` | Download (SHA-256 verified) & install optional MIT `u2.apk` for Unicode IME & fast JSON-RPC |
| `skill <print\|install>` | Print or install the embedded agent `SKILL.md` |
| `devices` / `status` | List attached ADB devices / inspect foreground app, size, rotation, lock state |
| `screen [--diff] [--session S] [--ocr\|--ocr-auto] [--max-elements N\|--all] [--shot PATH]` | Compact UI tree (`[epoch.n]`) + optional OCR + delta diffs |
| `tap <ref\|x,y> [--long MS] [--double] [--verify/--no-verify] [--strict-bounds]` | Tap or long-press verified ref or coordinates |
| `hold <ref\|x,y> [--ms 1000] [--verify/--no-verify]` | Dedicated press-and-hold gesture (games, drag handles, hold-to-record) |
| `tap-text <query> [--exact] [--ocr\|--ocr-fallback] [--index N] [--long MS] [--double]` | Find & tap text in one turn (fail-closed if ambiguous) |
| `find-image <template.png> [--threshold 0.85] [--crop X,Y,W,H] [--scales 1.0] [--tap]` | Native Rust coarse-to-fine NCC icon/sprite matcher |
| `read-list [--direction down\|up] [--max-screens 5] [--max-items 200]` | Scroll a list and collect overlap-deduplicated items in one call |
| `batch <file\|-> [--continue-on-error]` | Execute a validated JSON sequence of up to 100 steps under one device lock |
| `macro <start\|status\|stop\|run>` | Record CLI commands to JSON and replay them deterministically with zero LLM turns |
| `swipe` / `drag` / `scroll` | Touch gestures and directional scrolling |
| `type <text> [--ref R] [--clear] [--enter] [--allow-ascii-fallback]` | Clipboard-free Unicode/emoji typing via `AdbKeyboard` |
| `key <home\|back\|enter\|recents\|power\|volup\|voldown\|KEYCODE_*>` | Press hardware/navigation key |
| `open <uri> [--mime M] [--pkg P]` | Open URL, deep link, or `content://` URI via `ACTION_VIEW` |
| `share [file] [--to PKG] [--text S] [--mime M]` | Push via MediaStore and share media/text straight into an app (`ACTION_SEND`) |
| `popup dismiss [--policy allow\|deny\|dismiss] [--max 3] [--dry-run]` | Safely dismiss Android permission controllers and modal nag dialogs |
| `otp [--from S] [--pkg P] [--since-now] [--timeout 30]` | Extract 4–10 digit verification codes from active or incoming notifications |
| `wait [--text S] [--gone S] [--pkg P] [--settle] [--stable-frame\|--change] [--crop X,Y,W,H] [--ocr]` | Wait with monotonic deadline (exit `3` on timeout) |
| `shot <out> [--annotate] [--ocr] [--grid] [--grid-step 200] [--crop X,Y,W,H] [--raw]` | Capture screenshot with optional Set-of-Mark `[ref]` boxes, coordinate grid, and crop |
| `ocr <image_path>` | Run local OCR (Apple Vision or Tesseract fallback) on a local image |
| `push <local> [remote] [--gallery] [--overwrite]` / `pull` | Push/pull files; `--gallery` verifies MediaStore indexing and returns `content://` URI |
| `app <install\|uninstall\|launch\|stop\|clear\|list\|current>` | Full app lifecycle management |
| `notifications [--max 30] [--pkg P] [--redact]` | Read active posted notifications |
| `clipboard <get\|set>` | Explicit opt-in clipboard get/set |
| `rotate <auto\|portrait\|landscape\|0\|90\|180\|270>` / `theme <light\|dark\|auto>` | Orientation & dark/light mode switching with readback |
| `net <status\|wifi\|data\|offline\|online\|reset>` | Inspect or simulate Wi-Fi, mobile data, and offline mode (guards wireless ADB) |
| `battery <status\|set\|reset>` | Inspect or mock battery level/charging state for QA without root |
| `session <start\|status\|stop>` | Managed QA bundle (`video.mp4`, `vitals.json`, `crashes.json`, `logs.txt`, `summary.json`) |
| `logs <pkg> [--since 60] [--lines 120] [--level I] [--crash-only] [--strict-attribution]` | Multi-process + crash + ANR attributed `logcat` |
| `vitals [--pkg PKG]` | Battery, thermals, display, memory PSS, and HWUI `gfxinfo` |
| `record <start\|status\|stop\|discard>` | Durable `screenrecord` capture (1–180s) with strict ISO BMFF MP4 validation |
| `wake` / `stayon <usb\|ac\|wireless\|true\|off>` / `wifi <enable\|disable>` | Power and TCP/IP ADB management |
| `ime restore` / `state reset` / `shell <cmd...>` | Recovery helpers and explicit raw `adb shell` escape hatch |

**Exit codes:** `0` success · `1` runtime/device/lock error · `2` invalid arguments / `stale_ref` / `not_found` / `ambiguous_match` / `file_exists` · `3` `wait` timeout · `4` device unavailable or ambiguous.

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
