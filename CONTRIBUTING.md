# Contributing to Phontrol

Contributions, bug reports, and device compatibility reports are welcome!

## Development Setup

Prerequisites: Rust 1.88+ (`rustup`) and `adb` on `PATH`.

```bash
git clone https://github.com/tamler/phontrol.git
cd phontrol
cargo build
```

## Running Checks Locally

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --verbose
cargo build --release
```

## Guidelines

- Keep commands deterministic, fast, token-efficient, and safe by default (use `quote_shell_args` via `AdbClient::shell_args` for all structured remote ADB commands; never pass raw unescaped user arguments into `adb shell`).
- Preserve the unified `--json` output envelope (`{"ok": true|false, ...}`) and documented exit codes (`0/1/2/3/4`).
- `SKILL.md` at the repository root is embedded into the binary via `include_str!("../SKILL.md")`.
- Update `README.md`, `SKILL.md`, and `CHANGELOG.md` whenever CLI flags or commands change.
- Never commit personal device serials, logs, screenshots, binary APKs, or credentials.
