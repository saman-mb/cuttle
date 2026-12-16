#!/bin/sh
# cuttle bootstrap — install the binary, then join a cluster (worker) or
# prepare a coordinator. No root, no Docker.
#
#   curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh \
#     | sh -s -- --code XXXX-XXXX
#
# Flags:
#   --name NAME          name for the joining worker
#   --code CODE          join this cluster after install (agent service is automatic)
#   --coordinator URL    coordinator URL when discovery cannot reach it
#   --version TAG        install a specific release tag (default: latest)
#   --dest DIR           install directory (default: ~/.local/bin)
#   --no-litellm         coordinator path: skip the uv litellm install
set -eu

REPO="saman-mb/cuttle"
DEST="${HOME}/.local/bin"
VERSION=""
CODE="${CUTTLE_CODE:-}"
COORDINATOR=""
NODE_NAME=""
NO_LITELLM=0

usage() {
    cat <<'USAGE'
usage: install.sh [--code CODE] [--name NAME] [--coordinator URL] [--version TAG]
                  [--dest DIR] [--no-litellm]

  --name NAME          name for the joining worker
  --code CODE          join this cluster after install (agent service is automatic)
  --coordinator URL    coordinator URL when discovery cannot reach it
  --version TAG        install a specific release tag (default: latest)
  --dest DIR           install directory (default: ~/.local/bin)
  --no-litellm         coordinator path: skip the uv litellm install
USAGE
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
        --code) CODE="${2:-}"; shift 2 ;;
        --name) NODE_NAME="${2:-}"; shift 2 ;;
        --coordinator) COORDINATOR="${2:-}"; shift 2 ;;
        --version) VERSION="${2:-}"; shift 2 ;;
        --dest) DEST="${2:-}"; shift 2 ;;
        --no-litellm) NO_LITELLM=1; shift ;;
        -h|--help) usage ;;
        *) echo "error: unknown argument: $1" >&2; exit 1 ;;
    esac
done

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# --- download tool -----------------------------------------------------------
if command -v curl >/dev/null 2>&1; then
    # Keep a paired worker on the upgrade path, including its rollback copy.
# An explicit pairing code still requests enrollment.
if [ -z "$CODE" ] && [ -f "$HOME/.cuttle/agent/node.json" ] && [ -x "$DEST/cuttle" ]; then
  set -- upgrade
  if [ -n "$VERSION" ]; then set -- "$@" --version "${VERSION#v}"; fi
  exec "$DEST/cuttle" "$@"
fi

fetch() { curl -fsSL "$1" -o "$2"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -qO "$2" "$1"; }
else
    die "need curl or wget"
fi

# --- platform ----------------------------------------------------------------
os=$(uname -s 2>/dev/null || true)
arch=$(uname -m 2>/dev/null || true)
case "$os" in
    Darwin)
        case "$arch" in
            arm64|aarch64) target="aarch64-apple-darwin" ;;
            *) die "unsupported macOS architecture: $arch" ;;
        esac
        ;;
    Linux)
        case "$arch" in
            x86_64|amd64) target="x86_64-unknown-linux-gnu" ;;
            aarch64|arm64) target="aarch64-unknown-linux-gnu" ;;
            *) die "unsupported Linux architecture: $arch" ;;
        esac
        ;;
    *) die "unsupported OS: $os" ;;
esac

# --- release tag -------------------------------------------------------------
if [ -z "$VERSION" ]; then
    api="https://api.github.com/repos/${REPO}/releases/latest"
    latest_file="${TMPDIR:-/tmp}/cuttle-latest.$$"
    fetch "$api" "$latest_file" || die "cannot reach GitHub to find the latest release"
    VERSION=$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$latest_file" | head -1)
    rm -f "$latest_file"
    [ -n "$VERSION" ] || die "could not determine the latest release tag"
fi
case "$VERSION" in v*) ;; *) VERSION="v$VERSION" ;; esac
ver="${VERSION#v}"

asset="cuttle-${ver}-${target}.tar.gz"
base="https://github.com/${REPO}/releases/download/${VERSION}"
tmpdir=${TMPDIR:-/tmp}
tmpdir=${tmpdir%/}
tmp=$(mktemp -d "${tmpdir}/cuttle-install.XXXXXX") || die "cannot create a temp dir"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "installing cuttle ${VERSION} (${target})"
fetch "${base}/${asset}" "${tmp}/${asset}" || die "download failed: ${base}/${asset}"
fetch "${base}/SHA256SUMS" "${tmp}/SHA256SUMS" || die "download failed: SHA256SUMS"

expected=$(grep "  ${asset}\$" "${tmp}/SHA256SUMS" | awk '{print $1}')
[ -n "$expected" ] || die "no checksum for ${asset} in SHA256SUMS"
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "${tmp}/${asset}" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 "${tmp}/${asset}" | awk '{print $1}')
else
    die "need sha256sum or shasum to verify the download"
fi
[ "$actual" = "$expected" ] || die "checksum mismatch for ${asset}"

tar -xzf "${tmp}/${asset}" -C "$tmp" || die "cannot extract ${asset}"
mkdir -p "$DEST" || die "cannot create ${DEST}"
mv "${tmp}/cuttle" "${DEST}/cuttle" || die "cannot install to ${DEST}"
chmod +x "${DEST}/cuttle"
say "installed ${DEST}/cuttle"

case ":${PATH}:" in
    *":${DEST}:"*) ;;
    *) say "note: ${DEST} is not on PATH — add it:  export PATH=\"${DEST}:\$PATH\"" ;;
esac

# --- join or prepare the coordinator ----------------------------------------
if [ -n "$CODE" ]; then
    set -- join "$CODE"
    if [ -n "$COORDINATOR" ]; then set -- "$@" --coordinator "$COORDINATOR"; fi
    if [ -n "$NODE_NAME" ]; then set -- "$@" --name "$NODE_NAME"; fi
    "${DEST}/cuttle" "$@"
    say "joined. see the fleet:  ${DEST}/cuttle top"
    exit 0
fi

if [ "$NO_LITELLM" -eq 0 ]; then
    if command -v uv >/dev/null 2>&1; then
        say "installing litellm (the only Python component)"
        uv tool install 'litellm[proxy]' || say "note: litellm install failed — rerun: uv tool install 'litellm[proxy]'"
    else
        say "uv not found — install it, then:  uv tool install 'litellm[proxy]'"
    fi
fi
say "next on this coordinator:  ${DEST}/cuttle setup"
