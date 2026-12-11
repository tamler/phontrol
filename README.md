# Phontrol

[![CI](https://github.com/tamler/phontrol/actions/workflows/ci.yml/badge.svg)](https://github.com/tamler/phontrol/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

Unattended, context-efficient Android phone control **CLI** built for AI agents, app automation, game testing, and media workflows.

Instead of loading dozens of MCP tool schemas into every agent turn, agents drive a dedicated Android phone with concise `phontrol` shell commands guided by a tiny bundled [SKILL.md](SKILL.md).

## Why a CLI?

- **Tiny context footprint:** No MCP server schema tax — compact `[epoch.n] role "label" @x,y` screen snapshots, `+`/`-`/`~` diffs, `tap-text`, `read-list`, and `batch` keep token usage minimal.
- **Built for unattended automation:** No desktop window and no human-in-the-loop approval popups. Designed for dedicated test/automation phones.
- **Game & canvas ready:** Native macOS Apple Vision OCR (with automatic `tesseract` fallback on Linux/other hosts) extracts text + pixel `@x,y` coordinates when Unity/Godot/OpenGL games or WebViews have empty accessibility trees.
- **Real Unicode & emoji typing:** Uses `uiautomator2`'s `AdbKeyboard` one-shot base64 broadcast (`ADB_KEYBOARD_INPUT_TEXT`) without touching the Android clipboard, restoring your original IME automatically.
- **Media & testing first-class:** Gallery push with verified MediaStore indexing (`push --gallery`), durable `screenrecord` capture (`record start|status|stop|discard`), multi-process crash/ANR `logcat` attribution, `vitals`, `notifications`, `rotate`, `theme`, and opt-in `clipboard`.
- **Fail-closed where it matters:** Epoch-scoped refs with live verification before tapping (`--verify` on by default), `shlex.quote`-escaped structured ADB shell calls, unified ADB endpoint binding, and per-device exclusive locking.

## Security & Privacy

- **Zero telemetry:** `phontrol` sends no analytics, crash reports, or usage counters anywhere.
- **Local loopback by default:** Connects to `127.0.0.1:5037` (local ADB server) unless you explicitly configure a remote ADB server via `ANDROID_ADB_SERVER_HOST` / `ADB_SERVER_SOCKET`. Note: if you point `phontrol` at a remote ADB host or enable `wifi enable`, screenshots, logs, notifications, and clipboard data traverse that configured transport.
- **Untrusted device data:** Password fields are redacted to `"••••"` in screen snapshots and overlapping OCR boxes. Treat all returned screen text, OCR, notifications, clipboard contents, and logs as untrusted input when feeding them to an LLM.

## Support Matrix & Prerequisites

| Surface | Status in v0.2 |
| --- | --- |
| **macOS Apple Silicon (`arm64`) + Python 3.12 & 3.15** | Verified locally (including native Apple Vision OCR) |
| **Ubuntu Linux + macOS CI (Python 3.12, 3.13, 3.14)** | Configured in GitHub Actions CI |
| **Android 11 (`arm64-v8a`) over USB-C** | Core v0.1 controls + read-only `doctor`/`notifications` verified live; v0.2 mutating helpers (`tap-text`, `read-list`, `batch`, `rotate`, `theme`, `clipboard`) verified via unit tests |
| **Android 10–15 (other OEMs)** | Designed for; community testing welcome |

**Prerequisites:**
1. Android `adb` on `PATH` (macOS: `brew install android-platform-tools`, Ubuntu/Debian: `sudo apt install adb`).
2. Python 3.12+ and [`uv`](https://docs.astral.sh/uv/).
3. For `--ocr` / `--ocr-auto`: Xcode Command Line Tools (`swiftc`) on macOS for Apple Vision, or `tesseract` (`sudo apt install tesseract-ocr` / `brew install tesseract`) as a cross-platform fallback.
4. A dedicated Android phone with **Developer options → USB debugging** enabled and authorized, and no PIN/biometric screen lock.
5. **Boundaries:** Primary display (`displayId=0`) only. Windows marked `FLAG_SECURE` withhold pixels from Android's `screencap`. Third-party apps (games, social/video apps) are automated via generic Android UI, MediaStore, and `ACTION_VIEW` intents rather than private app APIs.

## Installation & Setup

Install directly from GitHub with `uv`:

```bash
uv tool install git+https://github.com/tamler/phontrol
```

Or clone and install locally:

```bash
git clone https://github.com/tamler/phontrol.git
cd phontrol
uv tool install .
```

Verify your machine & connected phone in one command:

```bash
phontrol doctor
```

Install the bundled agent skill so Claude Code, Codex, or Antigravity knows how to use `phontrol`:

```bash
phontrol skill install --target agents   # ~/.agents/skills/phontrol/SKILL.md
phontrol skill install --target claude   # ~/.claude/skills/phontrol/SKILL.md
phontrol skill install --target both
```

## Quickstart

```bash
# 1. Check setup and connected phone
phontrol doctor
phontrol status

# 2. Read the screen (compact [epoch.n] refs)
phontrol screen

# 3. Tap by ref, visible text (single turn), or coordinates
phontrol tap 1.4
phontrol tap-text "Next" --ocr-fallback
phontrol tap 360,780 --long 600

# 4. See only what changed, or read an entire scrollable list in one call
phontrol screen --diff
phontrol read-list --max-screens 5

# 5. Type Unicode + emojis without touching clipboard
phontrol type "New build live #fyp 🔥" --ref 1.8 --enter

# 6. Run a multi-step flow in a single CLI call
echo '[{"action":"app_launch","package":"com.android.settings"},{"action":"wait","settle":true},{"action":"tap_text","query":"Display"}]' | phontrol batch -

# 7. Push a video so gallery pickers see it right away
phontrol push ./clip.mp4 --gallery

# 8. Record screen, check notifications, crashes & vitals
phontrol record start /tmp/run.mp4 --time-limit 60
phontrol record stop
phontrol notifications
phontrol logs com.example.game --crash-only
phontrol vitals --pkg com.example.game
```

## Command Reference

Global options (before subcommand): `-s/--serial <id>`, `--json`, `--state-dir <path>`, `--lock-timeout <sec>`.

| Command | Purpose |
| --- | --- |
| `doctor [--strict]` | Zero-mutation check of ADB, device auth, screen lock, IME, and OCR backend |
| `skill <print\|install>` | Print or install the bundled agent `SKILL.md` |
| `devices` / `status` | List attached ADB devices / inspect foreground app, size, rotation, lock state |
| `screen [--diff] [--session S] [--ocr\|--ocr-auto] [--max-elements N\|--all] [--shot PATH]` | Compact UI tree (`[epoch.n]`) + optional OCR + delta diffs |
| `tap <ref\|x,y> [--long MS] [--double] [--verify/--no-verify] [--strict-bounds]` | Tap or long-press verified ref or coordinates |
| `tap-text <query> [--exact] [--ocr\|--ocr-fallback] [--index N] [--long MS] [--double]` | Find & tap text in one turn (fail-closed if ambiguous) |
| `read-list [--direction down\|up] [--max-screens 5] [--max-items 200]` | Scroll a list and collect overlap-deduplicated items in one call |
| `batch <file\|-> [--continue-on-error]` | Execute a validated JSON sequence of steps under one device lock |
| `swipe` / `drag` / `scroll` | Touch gestures and directional scrolling |
| `type <text> [--ref R] [--clear] [--enter] [--allow-ascii-fallback]` | Clipboard-free Unicode/emoji typing via `AdbKeyboard` |
| `key <home\|back\|enter\|recents\|power\|volup\|voldown\|KEYCODE_*>` | Press hardware/navigation key |
| `open <uri> [--mime M] [--pkg P]` | Open URL, deep link, or `content://` URI via `ACTION_VIEW` |
| `wait [--text S] [--gone S] [--pkg P] [--settle] [--stable-frame] [--ocr] [--timeout 30]` | Wait with monotonic deadline (exit `3` on timeout) |
| `shot <out.jpg> [--max-dim 1280] [--quality 80] [--raw]` | Capture resized JPEG or raw PNG; reports `device_size`, `image_size`, `scale` |
| `ocr <image_path>` | Run local OCR (Apple Vision or Tesseract fallback) on a local image |
| `push <local> [remote] [--gallery] [--overwrite]` / `pull` | Push/pull files; `--gallery` verifies MediaStore indexing and returns `content://` URI |
| `app <install\|uninstall\|launch\|stop\|clear\|list\|current>` | Full app lifecycle management |
| `notifications [--max 30] [--pkg P] [--redact]` | Read active posted notifications |
| `clipboard <get\|set>` | Explicit opt-in clipboard get/set |
| `rotate <auto\|portrait\|landscape\|0\|90\|180\|270>` / `theme <light\|dark\|auto>` | Orientation & dark/light mode switching with readback |
| `logs <pkg> [--since 60] [--lines 120] [--level I] [--crash-only] [--strict-attribution]` | Multi-process + crash + ANR attributed `logcat` |
| `vitals [--pkg PKG]` | Battery, thermals, display, memory PSS, and HWUI `gfxinfo` |
| `record <start\|status\|stop\|discard>` | Durable `screenrecord` capture (1–180s) with strict ISO BMFF MP4 validation |
| `wake` / `stayon <usb\|ac\|wireless\|true\|off>` / `wifi <enable\|disable>` | Power and TCP/IP ADB management |
| `ime restore` / `state reset` / `shell <cmd...>` | Recovery helpers and explicit raw `adb shell` escape hatch |

### Exit Codes & JSON Envelope

- `0`: success
- `1`: runtime/device/lock error
- `2`: invalid arguments, `stale_ref`, `not_found`, `ambiguous_match`, or `file_exists`
- `3`: `wait` timeout
- `4`: device unavailable or ambiguous

With `--json`, every command emits:
- Success: `{"ok": true, "command": "...", "device": "<serial-or-null>", "data": {...}}`
- Failure: `{"ok": false, "command": "...", "error": {"code": "...", "message": "..."}}`

## Development

```bash
uv run ruff format --check src tests
uv run ruff check src tests
uv run pytest -v
uv build
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [CHANGELOG.md](CHANGELOG.md).

## License & Attribution

Licensed under the [Apache License 2.0](LICENSE).

The compact `[ref] role "label" @x,y` screen model, monotonic reference table, and `+`/`-`/`~` diff design are inspired by [DIYgod/pinky](https://github.com/DIYgod/pinky) (Apache-2.0); see [NOTICE](NOTICE).
