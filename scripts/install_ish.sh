#!/bin/sh
# Install the static `ish` binary from a GitHub release: download, check the sha256, unpack, install.
#
#   curl -fsSL https://raw.githubusercontent.com/ish-harness/ish-harness/main/scripts/install_ish.sh | ISH_VERSION=0.2.1 sh
#
# Variables: ISH_VERSION (required, an exact release version), ISH_INSTALL_DIR (default ~/.local/bin),
# ISH_RELEASE_BASE (default https://github.com/ish-harness/ish-harness/releases/download; the script fetches
# $ISH_RELEASE_BASE/v$ISH_VERSION/ish-$ISH_VERSION-<arch>-unknown-linux-musl.tar.gz and its .sha256).
#
# The tarball holds one folder named like it without `.tar.gz`, with `ish` inside. The binary is copied to a temporary
# name in the install folder, run once, and only then renamed to `ish`, so a failure never leaves a partial `ish`.
#
# Everything runs inside main, called on the last line: a download cut short runs nothing.
set -eu

TMP=
PART=

fail() {
    printf 'ish install: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    if [ -n "$PART" ]; then rm -f "$PART"; fi
    if [ -n "$TMP" ]; then rm -rf "$TMP"; fi
}

main() {
    VERSION=${ISH_VERSION:-}
    [ -n "$VERSION" ] || fail "set ISH_VERSION to an exact release version, for example 0.2.1"
    case "$VERSION" in
        *[!0-9.]* | .* | *. | *..*) fail "ISH_VERSION must be an exact release version like 0.2.1, got $VERSION" ;;
    esac
    INSTALL_DIR=${ISH_INSTALL_DIR:-"${HOME:?HOME must be set}/.local/bin"}
    BASE=${ISH_RELEASE_BASE:-https://github.com/ish-harness/ish-harness/releases/download}

    [ "$(uname -s)" = Linux ] || fail "the static tarballs are for Linux"
    case "$(uname -m)" in
        x86_64 | amd64) ARCH=x86_64 ;;
        aarch64 | arm64) ARCH=aarch64 ;;
        *) fail "unsupported architecture $(uname -m)" ;;
    esac
    for tool in curl tar mktemp; do
        command -v "$tool" >/dev/null 2>&1 || fail "$tool is required"
    done
    if command -v sha256sum >/dev/null 2>&1; then
        SHA256="sha256sum"
    elif command -v shasum >/dev/null 2>&1; then
        SHA256="shasum -a 256"
    else
        fail "neither sha256sum nor shasum is installed: cannot check the download"
    fi

    TOP="ish-$VERSION-$ARCH-unknown-linux-musl"
    NAME="$TOP.tar.gz"
    TMP=$(mktemp -d)
    trap cleanup 0
    trap 'exit 1' 1 2 15

    curl -fsSL "$BASE/v$VERSION/$NAME" -o "$TMP/$NAME" || fail "cannot download $BASE/v$VERSION/$NAME"
    curl -fsSL "$BASE/v$VERSION/$NAME.sha256" -o "$TMP/$NAME.sha256" || fail "cannot download $NAME.sha256"

    WANT=
    LISTED=
    read -r WANT LISTED <"$TMP/$NAME.sha256" || true
    case "$WANT" in
        '' | *[!0-9a-f]*) fail "$NAME.sha256 holds no sha256" ;;
    esac
    [ "${#WANT}" -eq 64 ] || fail "$NAME.sha256 holds no sha256"
    case "$LISTED" in
        '' | "$NAME" | "*$NAME") ;;
        *) fail "$NAME.sha256 is for $LISTED, not $NAME" ;;
    esac
    # shellcheck disable=SC2086 # SHA256 is a command and its options
    HAVE=$($SHA256 "$TMP/$NAME") || fail "cannot compute the sha256 of $NAME"
    HAVE=${HAVE%% *}
    [ "$WANT" = "$HAVE" ] || fail "sha256 mismatch for $NAME"

    mkdir "$TMP/unpacked"
    tar -xzf "$TMP/$NAME" -C "$TMP/unpacked" "$TOP/ish" || fail "$NAME holds no $TOP/ish"
    BIN="$TMP/unpacked/$TOP/ish"
    if [ -L "$BIN" ] || [ ! -f "$BIN" ] || [ ! -s "$BIN" ]; then
        fail "$TOP/ish in $NAME is not a regular file"
    fi

    mkdir -p "$INSTALL_DIR"
    PART="$INSTALL_DIR/.ish.install.$$"
    cp "$BIN" "$PART"
    chmod 755 "$PART"
    OUT=$("$PART" --version) || fail "the downloaded ish does not run"
    [ "${OUT##* }" = "$VERSION" ] || fail "the downloaded ish reports '$OUT', expected version $VERSION"
    mv -f "$PART" "$INSTALL_DIR/ish"
    PART=
    printf '%s installed to %s/ish\n' "$OUT" "$INSTALL_DIR"
}

main "$@"
