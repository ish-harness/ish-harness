#!/bin/sh
# Install the static `ish` binary from a GitHub release: download, check the sha256, unpack.
#
#   ISH_VERSION=0.2.1 sh install_ish.sh
#
# Variables: ISH_VERSION (required, an exact release version), ISH_INSTALL_DIR (default ~/.local/bin),
# ISH_RELEASE_BASE (default https://github.com/ish-harness/ish-harness/releases/download).
set -eu

VERSION=${ISH_VERSION:?set ISH_VERSION to an exact release version, for example 0.2.1}
INSTALL_DIR=${ISH_INSTALL_DIR:-"${HOME:?HOME must be set}/.local/bin"}
BASE=${ISH_RELEASE_BASE:-https://github.com/ish-harness/ish-harness/releases/download}

[ "$(uname -s)" = Linux ] || { echo "ish install: the static tarballs are for Linux" >&2; exit 1; }
case "$(uname -m)" in
    x86_64|amd64) ARCH=x86_64 ;;
    aarch64|arm64) ARCH=aarch64 ;;
    *) echo "ish install: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
NAME="ish-$VERSION-$ARCH-unknown-linux-musl.tar.gz"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' 0
trap 'exit 1' 1 2 15
curl -fsSL "$BASE/v$VERSION/$NAME" -o "$TMP/$NAME"
curl -fsSL "$BASE/v$VERSION/$NAME.sha256" -o "$TMP/$NAME.sha256"
WANT=$(cut -d' ' -f1 "$TMP/$NAME.sha256")
if command -v sha256sum >/dev/null 2>&1; then
    HAVE=$(sha256sum "$TMP/$NAME" | cut -d' ' -f1)
else
    HAVE=$(shasum -a 256 "$TMP/$NAME" | cut -d' ' -f1)
fi
[ "$WANT" = "$HAVE" ] || { echo "ish install: sha256 mismatch for $NAME" >&2; exit 1; }
tar -xzf "$TMP/$NAME" -C "$TMP" ish
mkdir -p "$INSTALL_DIR"
mv "$TMP/ish" "$INSTALL_DIR/ish"
chmod 755 "$INSTALL_DIR/ish"
"$INSTALL_DIR/ish" --version
