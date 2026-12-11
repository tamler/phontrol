# Contributing to Phontrol

Contributions, bug reports, and device compatibility reports are welcome!

## Development Setup

```bash
git clone https://github.com/tamler/phontrol.git
cd phontrol
uv sync --all-groups
```

## Running Checks Locally

```bash
uv run ruff format --check src tests
uv run ruff check src tests
uv run pytest -v
```

## Guidelines

- Keep commands deterministic, token-efficient, and safe by default (use `shlex.quote` via `AdbClient.shell_args` for all structured remote ADB commands; never pass raw unescaped user arguments into `adb shell`).
- Preserve the unified `--json` output envelope (`{"ok": true|false, ...}`) and documented exit codes (`0/1/2/3/4`).
- Keep `SKILL.md` and `src/phontrol/data/SKILL.md` identical (verified automatically by `tests/test_v02.py`).
- Update `README.md` and `CHANGELOG.md` whenever CLI flags or commands change.
- Never commit personal device serials, logs, screenshots, or credentials.
