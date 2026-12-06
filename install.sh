#!/bin/sh
# locald installer
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/wycats/locald/main/install.sh | sh
#
# Environment variables:
#   LOCALD_VERSION        - Version to install (default: "latest")
#   LOCALD_INSTALL_DIR    - Installation directory (default: "$HOME/.local/bin")
#   LOCALD_NO_MODIFY_PATH - Set to skip PATH modification hint (default: unset)
#   LOCALD_FORCE          - Set to "1" to overwrite an active installation
#
# This script:
#   1. Detects your OS (Linux, macOS) and architecture (x86_64, aarch64)
#   2. Downloads the appropriate binary from GitHub Releases
#   3. Verifies the SHA256 checksum (and code signature on macOS)
#   4. Installs to ~/.local/bin (or LOCALD_INSTALL_DIR) without invoking sudo
#   5. Prompts you to run `sudo <install-dir>/locald admin setup`

set -eu

VERSION="${LOCALD_VERSION:-latest}"
if [ "$VERSION" != "latest" ]; then
    VERSION="${VERSION#v}"
fi
INSTALL_DIR="${LOCALD_INSTALL_DIR:-$HOME/.local/bin}"
REPO="wycats/locald"

_tmp=""
_install_tmp=""

cleanup() {
    if [ -n "$_tmp" ]; then
        rm -rf "$_tmp"
    fi
    if [ -n "$_install_tmp" ]; then
        rm -f "$_install_tmp"
    fi
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd uname
    need_cmd awk
    need_cmd tr

    if ! command -v sha256sum > /dev/null 2>&1 && ! command -v shasum > /dev/null 2>&1; then
        err "Required command 'sha256sum' or 'shasum' not found. Please install one and try again."
    fi

    local _arch
    _arch="$(detect_arch)"
    if [ -z "$_arch" ]; then
        err "Unsupported architecture: $(uname -m). locald supports x86_64 and aarch64."
    fi

    local _os
    _os="$(detect_os)"
    case "$_os" in
        linux | macos)
            ;;
        *)
            err "Unsupported operating system: $(uname -s). locald supports Linux and macOS (x86_64 and aarch64)."
            ;;
    esac

    if [ "$_os" = "macos" ]; then
        need_cmd codesign
    fi

    guard_running_installation "$_os"

    local _artifact="locald-${_os}-${_arch}"
    local _base_url

    if [ "$VERSION" = "latest" ]; then
        _base_url="https://github.com/$REPO/releases/latest/download"
    else
        _base_url="https://github.com/$REPO/releases/download/v${VERSION}"
    fi

    local _tarball_url="${_base_url}/${_artifact}.tar.gz"
    local _checksum_url="${_base_url}/${_artifact}.tar.gz.sha256"

    say "Installing locald for ${_os}-${_arch}..."
    say ""

    # Create temp directory
    _tmp="$(mktemp -d)"
    trap cleanup EXIT

    local _tarball_path="${_tmp}/${_artifact}.tar.gz"
    local _checksum_path="${_tmp}/${_artifact}.tar.gz.sha256"

    # Download tarball
    say "Downloading ${_tarball_url}..."
    ensure curl -fsSL "$_tarball_url" -o "$_tarball_path"

    # Download and verify checksum
    say "Verifying checksum..."
    ensure curl -fsSL "$_checksum_url" -o "$_checksum_path"
    verify_sha256 "$_tarball_path" "$_checksum_path"

    # Extract
    say "Extracting..."
    ensure tar -xzf "$_tarball_path" -C "$_tmp"

    if [ ! -f "$_tmp/locald" ]; then
        err "Downloaded archive does not contain expected 'locald' binary."
    fi

    if [ "$_os" = "macos" ]; then
        say "Verifying code signature..."
        ensure codesign --verify --deep --strict "$_tmp/locald"
    fi

    # Re-check right before replacing the live binary in case a daemon started during download
    guard_running_installation "$_os"

    # Atomic install into INSTALL_DIR
    ensure mkdir -p "$INSTALL_DIR"
    _install_tmp="$INSTALL_DIR/.locald.tmp.$$"
    ensure install -m 755 "$_tmp/locald" "$_install_tmp"
    ensure mv -f "$_install_tmp" "$INSTALL_DIR/locald"
    _install_tmp=""

    # On Linux, locald-shim is included in the tarball but shouldn't be installed directly;
    # `sudo locald admin setup` installs the embedded privileged companion components.

    say ""
    say "✓ Installed locald to $INSTALL_DIR/locald"

    # Check if install dir is in PATH
    if [ -z "${LOCALD_NO_MODIFY_PATH:-}" ]; then
        case ":$PATH:" in
            *":$INSTALL_DIR:"*)
                # Already in PATH
                ;;
            *)
                say ""
                say "Add $INSTALL_DIR to your PATH by adding this to your shell profile:"
                say ""
                say "    export PATH=\"\$PATH:$INSTALL_DIR\""
                say ""
                ;;
        esac
    fi

    # Next steps
    say "────────────────────────────────────────────────────────────────"
    say ""
    say "Next steps:"
    say ""
    say "  1. Complete privileged setup (required once):"
    say ""
    say "       sudo $INSTALL_DIR/locald admin setup"
    say ""
    say "  2. Start using locald in any project:"
    say ""
    say "       cd your-project"
    say "       locald try 'pnpm dev --port \"\$PORT\"'"
    say ""
    say "For more information: https://github.com/$REPO"
    say ""
}

guard_running_installation() {
    local _os="$1"
    if [ ! -x "$INSTALL_DIR/locald" ] || [ "${LOCALD_FORCE:-0}" = "1" ]; then
        return 0
    fi

    local _active=0
    if "$INSTALL_DIR/locald" ping > /dev/null 2>&1; then
        _active=1
    elif [ "$_os" = "macos" ] && command -v launchctl > /dev/null 2>&1; then
        if launchctl print "gui/$(id -u)/com.locald.agent" > /dev/null 2>&1; then
            _active=1
        fi
    fi

    if [ "$_active" = "1" ]; then
        err "An active locald installation already exists at $INSTALL_DIR/locald.
Run '$INSTALL_DIR/locald selfupgrade' to upgrade safely in place.
If you are recovering a broken install or migrating from an older build without macOS selfupgrade, re-run with LOCALD_FORCE=1."
    fi
}

verify_sha256() {
    local _file="$1"
    local _checksum_file="$2"

    local _expected
    _expected="$(awk 'NF { print $1; exit }' "$_checksum_file" | tr 'A-F' 'a-f')"
    if [ "${#_expected}" -ne 64 ]; then
        err "Invalid checksum file format in $_checksum_file."
    fi

    local _actual
    if command -v sha256sum > /dev/null 2>&1; then
        _actual="$(sha256sum "$_file" | awk '{ print $1 }' | tr 'A-F' 'a-f')"
    else
        _actual="$(shasum -a 256 "$_file" | awk '{ print $1 }' | tr 'A-F' 'a-f')"
    fi

    if [ "$_actual" != "$_expected" ]; then
        err "Checksum verification failed!
Expected: $_expected
Actual:   $_actual"
    fi
}

detect_arch() {
    local _cputype
    _cputype="$(uname -m)"
    case "$_cputype" in
        x86_64 | x86-64 | x64 | amd64)
            echo "x86_64"
            ;;
        aarch64 | arm64)
            echo "aarch64"
            ;;
        *)
            echo ""
            ;;
    esac
}

detect_os() {
    local _ostype
    _ostype="$(uname -s)"
    case "$_ostype" in
        Linux | linux)
            echo "linux"
            ;;
        Darwin | darwin)
            echo "macos"
            ;;
        MINGW* | MSYS* | CYGWIN* | Windows_NT)
            echo "windows"
            ;;
        *)
            echo "unknown"
            ;;
    esac
}

say() {
    printf '%s\n' "$*"
}

err() {
    say "Error: $*" >&2
    exit 1
}

need_cmd() {
    if ! command -v "$1" > /dev/null 2>&1; then
        err "Required command '$1' not found. Please install it and try again."
    fi
}

ensure() {
    if ! "$@"; then
        err "Command failed: $*"
    fi
}

main "$@"
