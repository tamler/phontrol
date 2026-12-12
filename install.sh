#!/bin/sh
# phontrol installer — downloads a prebuilt binary from GitHub Releases and verifies its SHA-256 checksum.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/tamler/phontrol/main/install.sh | sh
# Environment overrides:
#   PHONTROL_VERSION     Pin a release tag (e.g. v0.5.0). Defaults to latest.
#   PHONTROL_INSTALL_DIR Target directory. Defaults to $HOME/.local/bin.
set -eu

REPO="tamler/phontrol"
INSTALL_DIR="${PHONTROL_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${PHONTROL_VERSION:-latest}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Darwin)
    case "$ARCH" in
      arm64|aarch64) ARCHIVE="phontrol-macos-arm64.tar.gz" ;;
      x86_64)        ARCHIVE="phontrol-macos-x86_64.tar.gz" ;;
      *)
        echo "error: unsupported macOS architecture: $ARCH" >&2
        exit 1
        ;;
    esac
    ;;
  Linux)
    case "$ARCH" in
      x86_64|amd64) ARCHIVE="phontrol-linux-x86_64.tar.gz" ;;
      *)
        echo "error: unsupported Linux architecture: $ARCH (build from source with 'cargo install --git https://github.com/$REPO')" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "error: unsupported OS: $OS (build from source with 'cargo install --git https://github.com/$REPO')" >&2
    exit 1
    ;;
esac

# Resolve `latest` to a single concrete tag ONCE so the archive and its .sha256
# always come from the exact same release even if a new release is published mid-run.
if [ "$VERSION" = "latest" ]; then
  EFFECTIVE_URL="$(curl --proto '=https' --tlsv1.2 -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")"
  RESOLVED_TAG="${EFFECTIVE_URL##*/}"
  if [ -z "$RESOLVED_TAG" ] || [ "$RESOLVED_TAG" = "latest" ]; then
    echo "error: failed to resolve latest release tag from $EFFECTIVE_URL" >&2
    exit 1
  fi
  VERSION="$RESOLVED_TAG"
fi

BASE_URL="https://github.com/$REPO/releases/download/$VERSION"

TMPDIR_WORK="$(mktemp -d)"
cleanup() {
  rm -rf "$TMPDIR_WORK"
}
trap cleanup EXIT INT TERM

echo "Downloading $ARCHIVE ($VERSION)..."
curl --proto '=https' --tlsv1.2 -fsSL "$BASE_URL/$ARCHIVE" -o "$TMPDIR_WORK/$ARCHIVE"
curl --proto '=https' --tlsv1.2 -fsSL "$BASE_URL/$ARCHIVE.sha256" -o "$TMPDIR_WORK/$ARCHIVE.sha256"

EXPECTED="$(awk '{print $1}' "$TMPDIR_WORK/$ARCHIVE.sha256")"
if [ -z "$EXPECTED" ]; then
  echo "error: failed to read expected SHA-256 checksum." >&2
  exit 1
fi

if command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "$TMPDIR_WORK/$ARCHIVE" | awk '{print $1}')"
elif command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMPDIR_WORK/$ARCHIVE" | awk '{print $1}')"
else
  echo "error: neither shasum nor sha256sum is installed; refusing unverified binary." >&2
  exit 1
fi

if [ "$ACTUAL" != "$EXPECTED" ]; then
  echo "error: SHA-256 mismatch! expected=$EXPECTED actual=$ACTUAL" >&2
  exit 1
fi

tar -xzf "$TMPDIR_WORK/$ARCHIVE" -C "$TMPDIR_WORK" phontrol
if [ ! -f "$TMPDIR_WORK/phontrol" ] || [ -L "$TMPDIR_WORK/phontrol" ]; then
  echo "error: extracted archive did not contain regular file 'phontrol'." >&2
  exit 1
fi
chmod 755 "$TMPDIR_WORK/phontrol"

# Verify the binary actually executes on this OS/libc BEFORE replacing any installed copy.
if ! VER_OUT="$("$TMPDIR_WORK/phontrol" --version 2>&1)"; then
  echo "error: downloaded binary cannot run on this system (incompatible libc/OS?): $VER_OUT" >&2
  echo "hint: build from source with: cargo install --git https://github.com/$REPO" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
STAGE_TARGET="$INSTALL_DIR/.phontrol.new.$$"
cp "$TMPDIR_WORK/phontrol" "$STAGE_TARGET"
chmod 755 "$STAGE_TARGET"
mv -f "$STAGE_TARGET" "$INSTALL_DIR/phontrol"

echo "Installed $VER_OUT to $INSTALL_DIR/phontrol (SHA-256 verified)."

case ":${PATH:-}:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    echo ""
    echo "Add $INSTALL_DIR to your PATH:"
    echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac
