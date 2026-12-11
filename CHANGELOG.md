# Changelog

All notable changes to `phontrol` are documented in this file.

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
