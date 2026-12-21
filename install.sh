#!/usr/bin/env sh
# Install script for omni (Linux and macOS).
#
# Usage:
#   curl -LsSf https://raw.githubusercontent.com/WarrDoge/omni/main/install.sh | sh
#   OMNI_VERSION=v0.1.0 OMNI_INSTALL_DIR="$HOME/.local/bin" sh install.sh

set -eu

REPO="WarrDoge/omni"
INSTALL_DIR="${OMNI_INSTALL_DIR:-${XDG_BIN_HOME:-$HOME/.local/bin}}"
VERSION="${OMNI_VERSION:-${1:-}}"

say() {
    printf 'omni-install: %s\n' "$*"
}

err() {
    printf 'omni-install: error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || err "required command not found: $1"
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$arch" in
        x86_64|amd64) arch="x86_64" ;;
        aarch64|arm64) arch="aarch64" ;;
        *) err "unsupported architecture: $arch" ;;
    esac

    case "$os" in
        Linux) printf '%s-unknown-linux-gnu\n' "$arch" ;;
        Darwin) printf '%s-apple-darwin\n' "$arch" ;;
        *) err "unsupported operating system: $os (use install.ps1 on Windows)" ;;
    esac
}

resolve_version() {
    if [ -n "$VERSION" ]; then
        case "$VERSION" in
            v*) printf '%s\n' "$VERSION" ;;
            *) printf 'v%s\n' "$VERSION" ;;
        esac
        return
    fi

    # Follow the /releases/latest redirect to resolve the exact tag name without API rate limits.
    final_url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")"
    tag="${final_url##*/}"
    case "$tag" in
        v*) printf '%s\n' "$tag" ;;
        *) err "failed to resolve latest release tag from ${final_url}" ;;
    esac
}

verify_sha256() {
    archive_path="$1"
    checksum_path="$2"
    expected="$(awk '{ print $1 }' "$checksum_path" | tr '[:upper:]' '[:lower:]')"
    [ -n "$expected" ] || err "empty checksum file"

    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$archive_path" | awk '{ print $1 }' | tr '[:upper:]' '[:lower:]')"
    elif command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$archive_path" | awk '{ print $1 }' | tr '[:upper:]' '[:lower:]')"
    else
        err "neither sha256sum nor shasum found to verify download"
    fi

    [ "$expected" = "$actual" ] || err "SHA-256 mismatch (expected ${expected}, got ${actual})"
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd mktemp

    target="$(detect_target)"
    tag="$(resolve_version)"
    asset="omni-${tag}-${target}.tar.gz"
    base_url="https://github.com/${REPO}/releases/download/${tag}"

    tmpdir="$(mktemp -d)"
    trap 'rm -rf "$tmpdir"' EXIT INT TERM

    say "downloading ${asset} (${tag})..."
    curl -fsSL "${base_url}/${asset}" -o "${tmpdir}/${asset}"
    curl -fsSL "${base_url}/${asset}.sha256" -o "${tmpdir}/${asset}.sha256"

    verify_sha256 "${tmpdir}/${asset}" "${tmpdir}/${asset}.sha256"

    tar -xzf "${tmpdir}/${asset}" -C "$tmpdir"
    extracted_bin="${tmpdir}/omni-${tag}-${target}/omni"
    [ -f "$extracted_bin" ] || err "archive did not contain expected binary ${extracted_bin}"

    mkdir -p "$INSTALL_DIR"
    chmod 755 "$extracted_bin"
    mv "$extracted_bin" "${INSTALL_DIR}/omni"

    say "installed $("${INSTALL_DIR}/omni" --version) to ${INSTALL_DIR}/omni"

    case ":${PATH}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            say "add ${INSTALL_DIR} to your PATH:"
            # shellcheck disable=SC2016
            printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
            ;;
    esac
}

main "$@"
