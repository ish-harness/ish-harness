#!/bin/sh

# Build the `ish` CLI (which includes `ish code`) from the ish-harness source
# repository and install it without sudo.
set -eu

REPO_BASE="https://github.com/ish-harness"
INSTALL_DIR=${ISH_CODE_INSTALL_DIR:-"${HOME:?HOME must be set}/.local/bin"}
ISH_HARNESS_REF=${ISH_HARNESS_REF:-main}
TEMP_BINARY=

case "$(uname -s)" in
    Darwin|Linux) ;;
    *)
        printf 'ish installer currently supports macOS and Linux.\n' >&2
        exit 1
        ;;
esac

for command in git cargo rustc; do
    if ! command -v "$command" >/dev/null 2>&1; then
        printf 'ish installer: required command not found: %s\n' "$command" >&2
        if [ "$command" = cargo ] || [ "$command" = rustc ]; then
            printf 'Install Rust 1.97 or newer from https://rustup.rs/ and try again.\n' >&2
        fi
        exit 1
    fi
done

TMP_ROOT=${TMPDIR:-/tmp}
BUILD_DIR=$(mktemp -d "${TMP_ROOT%/}/ish-install.XXXXXX")
cleanup() {
    if [ -n "$TEMP_BINARY" ]; then
        rm -f "$TEMP_BINARY"
    fi
    rm -rf "$BUILD_DIR"
}
trap cleanup 0
trap 'exit 1' 1 2 15

printf 'ish installer: fetching ish-harness (%s)\n' "$ISH_HARNESS_REF"
git clone --quiet --depth 1 --branch "$ISH_HARNESS_REF" \
    "$REPO_BASE/ish-harness.git" "$BUILD_DIR/ish-harness"

printf 'ish installer: building release binary with %s\n' "$(rustc --version)"
cargo build --release --locked --target-dir "$BUILD_DIR/target" \
    --manifest-path "$BUILD_DIR/ish-harness/Cargo.toml" -p ish-cli

SOURCE_BINARY="$BUILD_DIR/target/release/ish"
if [ ! -x "$SOURCE_BINARY" ]; then
    printf 'ish installer: build completed but binary was not found at %s\n' \
        "$SOURCE_BINARY" >&2
    exit 1
fi

mkdir -p "$INSTALL_DIR"
TEMP_BINARY="$INSTALL_DIR/.ish.$$"
cp "$SOURCE_BINARY" "$TEMP_BINARY"
chmod 755 "$TEMP_BINARY"
mv -f "$TEMP_BINARY" "$INSTALL_DIR/ish"

printf 'Installed ish to %s/ish\n' "$INSTALL_DIR"
case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
        printf 'Add this directory to PATH to run `ish`:\n  export PATH="%s:$PATH"\n' \
            "$INSTALL_DIR"
        ;;
esac
printf 'Run `ish code --help` to get started.\n'
