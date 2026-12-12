# Changelog

All notable changes to `phontrol` are documented in this file.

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
