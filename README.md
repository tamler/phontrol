# Phontrol

Unattended, context-efficient Android phone control **CLI** built for AI agents, app automation, game testing, and media workflows.

Instead of loading dozens of MCP tool schemas into every agent turn, agents drive a dedicated Android phone with concise `phontrol` shell commands guided by a tiny [SKILL.md](SKILL.md).

## Why a CLI?

- **Tiny context footprint:** No MCP server schema tax — compact `[epoch.n] role "label" @x,y` screen snapshots and `+`/`-`/`~` diffs keep token usage minimal.
- **Built for unattended automation:** No desktop window and no human-in-the-loop approval popups. Designed for dedicated test/automation phones.
- **Game & canvas ready:** Native macOS Apple Vision OCR (`--ocr` / `--ocr-auto`) extracts text + pixel `@x,y` coordinates when Unity/Godot/OpenGL games or WebViews have empty accessibility trees.
- **Real Unicode & emoji typing:** Uses `uiautomator2`'s `AdbKeyboard` one-shot base64 broadcast (`ADB_KEYBOARD_INPUT_TEXT`) without touching the Android clipboard, restoring your original IME automatically.
- **Media & testing first-class:** Gallery push with verified MediaStore indexing (`push --gallery`), durable `screenrecord` capture (`record start|status|stop|discard`), multi-process crash/ANR `logcat` attribution, and `vitals` (`battery`, `thermal`, `meminfo`, `gfxinfo`).
- **Fail-closed safety where it matters:** Epoch-scoped refs with live verification before tapping (`--verify` on by default), `shlex.quote`-escaped structured ADB shell calls, unified ADB endpoint binding, and per-device exclusive locking.

## Support Matrix & Prerequisites

| Surface | Status in v0.1 |
| --- | --- |
| **macOS Apple Silicon (`arm64`) + Python 3.12 & 3.15** | Verified (including native Apple Vision OCR) |
| **Android 11 (`arm64-v8a`) over USB-C** | Verified live (`ViMASS VPhone_22`) |
| **macOS Intel, Linux (non-OCR), Android 10–15** | Designed for; not yet verified in CI |

**Prerequisites:**
1. Android `adb` on `PATH` (macOS: `brew install android-platform-tools`).
2. Python 3.12+ and [`uv`](https://docs.astral.sh/uv/).
3. On macOS, Xcode Command Line Tools (`swiftc`) for native Vision OCR (compiled on demand and cached in `$XDG_CACHE_HOME/phontrol/`).
4. A dedicated Android phone with **Developer options → USB debugging** enabled and authorized, and no PIN/biometric screen lock.
5. **Boundaries:** Primary display (`displayId=0`) only in v0.1. Windows marked `FLAG_SECURE` withhold pixels from Android's `screencap`. Third-party apps (games, TikTok, CapCut, etc.) are automated via generic Android UI, MediaStore, and `ACTION_VIEW` intents rather than private app APIs.

## Installation

Install directly from GitHub with `uv`:

```bash
uv tool install git+https://github.com/tamler/phontrol
```

Or clone and install locally:

```bash
git clone https://github.com/tamler/phontrol.git
cd phontrol
uv tool install .
# or editable during development:
uv tool install --editable .
```

To install the agent skill for Claude Code / Codex / Antigravity:

```bash
mkdir -p ~/.agents/skills/phontrol
cp SKILL.md ~/.agents/skills/phontrol/SKILL.md
```

## Quickstart

```bash
# 1. Check connected phone
phontrol devices
phontrol status

# 2. Read the screen (compact [epoch.n] refs)
phontrol screen

# 3. Tap by ref (verifies control still matches before tapping) or x,y
phontrol tap 1.4
phontrol tap 360,780 --long 600

# 4. See only what changed
phontrol screen --diff

# 5. Type Unicode + emojis without touching clipboard
phontrol type "New build live #fyp 🔥" --ref 1.8 --enter

# 6. Game / sparse UI screen with macOS Vision OCR + resized screenshot
phontrol screen --ocr-auto --shot /tmp/game.jpg

# 7. Push a video so gallery pickers (TikTok/CapCut/Photos) see it right away
phontrol push ./clip.mp4 --gallery

# 8. Record screen, check crashes & vitals
phontrol record start /tmp/run.mp4 --time-limit 60
phontrol record stop
phontrol logs com.example.game --crash-only
phontrol vitals --pkg com.example.game
```

## Command Reference

Global options (before subcommand): `-s/--serial <id>`, `--json`, `--state-dir <path>`, `--lock-timeout <sec>`.

| Command | Purpose |
| --- | --- |
| `devices` | List attached ADB devices |
| `status` | Foreground app, screen size, orientation, lock state, hardware key |
| `screen [--diff] [--session S] [--ocr\|--ocr-auto] [--max-elements N\|--all] [--shot PATH]` | Compact UI tree (`[epoch.n]`) + optional Vision OCR + delta diffs |
| `tap <ref\|x,y> [--long MS] [--double] [--verify/--no-verify] [--strict-bounds]` | Tap or long-press verified ref or coordinates |
| `swipe <x1,y1> <x2,y2> [--ms 300]` | Swipe gesture |
| `drag <x1,y1> <x2,y2> [--ms 650]` | Drag gesture |
| `scroll <up\|down\|left\|right> [--distance 0.6]` | Directional scroll |
| `type <text> [--ref R] [--clear] [--enter] [--allow-ascii-fallback]` | Clipboard-free Unicode/emoji typing via `AdbKeyboard` |
| `key <home\|back\|enter\|recents\|power\|volup\|voldown\|KEYCODE_*>` | Press hardware/navigation key |
| `open <uri> [--mime M] [--pkg P]` | Open URL, deep link, or `content://` URI via `ACTION_VIEW` |
| `wait [--text S] [--gone S] [--pkg P] [--settle] [--stable-frame] [--ocr] [--timeout 30]` | Wait with monotonic deadline (exit `3` on timeout) |
| `shot <out.jpg> [--max-dim 1280] [--quality 80] [--raw]` | Capture resized JPEG or raw PNG; reports `device_size`, `image_size`, `scale` |
| `ocr <image_path>` | Run macOS Vision OCR on any local PNG/JPG |
| `push <local> [remote] [--gallery] [--overwrite]` | Push file; `--gallery` indexes via MediaStore and returns `content://` URI |
| `pull <remote> <local>` | Pull file from device |
| `app <install\|uninstall\|launch\|stop\|clear\|list\|current>` | Full app lifecycle management |
| `logs <pkg> [--since 60] [--lines 120] [--level I] [--crash-only] [--strict-attribution]` | Multi-process + crash + ANR attributed `logcat` |
| `vitals [--pkg PKG]` | Battery, thermals, display, memory PSS, and HWUI `gfxinfo` |
| `record <start\|status\|stop\|discard>` | Durable `screenrecord` capture (1–180s) with MP4 box verification |
| `wake` / `stayon <usb\|ac\|wireless\|true\|off>` | Wake display / configure stay-awake |
| `wifi <enable\|disable>` | Switch between USB and TCP/IP ADB with serial check & rollback |
| `ime restore` / `state reset` | Recover IME or reset refs (bumps epoch; preserves recordings) |
| `shell <cmd...>` | Explicit raw `adb shell` escape hatch |

### Exit Codes & JSON Envelope

- `0`: success
- `1`: runtime/device/lock error
- `2`: invalid arguments, `stale_ref`, or `file_exists`
- `3`: `wait` timeout
- `4`: device unavailable or ambiguous

With `--json`, every command emits:
- Success: `{"ok": true, "command": "...", "device": "<serial-or-null>", "data": {...}}`
- Failure: `{"ok": false, "command": "...", "error": {"code": "...", "message": "..."}}`

## Development

```bash
uv run ruff check src tests
uv run pytest -v
uv build
```

## License & Attribution

Licensed under the [Apache License 2.0](LICENSE).

The compact `[ref] role "label" @x,y` screen model, monotonic reference table, and `+`/`-`/`~` diff design are inspired by [DIYgod/pinky](https://github.com/DIYgod/pinky) (Apache-2.0); see [NOTICE](NOTICE).
