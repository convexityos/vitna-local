#!/usr/bin/env bash
set -euo pipefail

# Installs a prebuilt, SHA-256 verified vitna-local binary for Linux or macOS.
# Zero telemetry. Source: https://github.com/convexityos/vitna-local

REPO="${VITNA_LOCAL_REPO:-convexityos/vitna-local}"
VERSION="${VITNA_LOCAL_VERSION:-}"
INSTALL_DIR="${VITNA_LOCAL_DIR:-$HOME/.local/bin}"

while (( $# )); do
  case "$1" in
    --version)
      (( $# >= 2 )) || { echo "Missing value for --version" >&2; exit 1; }
      VERSION="$2"
      shift 2
      ;;
    --dir)
      (( $# >= 2 )) || { echo "Missing value for --dir" >&2; exit 1; }
      INSTALL_DIR="$2"
      shift 2
      ;;
    -h|--help)
      cat <<'USAGE'
Usage: install.sh [--version v0.1.0] [--dir ~/.local/bin]

Environment overrides:
  VITNA_LOCAL_VERSION   Release tag to install (defaults to latest release)
  VITNA_LOCAL_DIR       Target directory (default: ~/.local/bin)
  VITNA_LOCAL_REPO      GitHub repo slug (default: convexityos/vitna-local)
USAGE
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
      aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
      *) echo "Unsupported Linux architecture: $ARCH" >&2; exit 1 ;;
    esac
    ;;
  Darwin)
    case "$ARCH" in
      arm64|aarch64) TARGET="aarch64-apple-darwin" ;;
      x86_64) TARGET="x86_64-apple-darwin" ;;
      *) echo "Unsupported macOS architecture: $ARCH" >&2; exit 1 ;;
    esac
    ;;
  *)
    echo "Unsupported OS: $OS (use install.ps1 on Windows)" >&2
    exit 1
    ;;
esac

ARCHIVE="vitna-local-${TARGET}.tar.gz"
if [[ -n "$VERSION" ]]; then
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
  LABEL="${VERSION}"
else
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
  LABEL="latest"
fi

TMP_DIR="$(mktemp -d)"
cleanup() { rm -rf "$TMP_DIR"; }
trap cleanup EXIT

echo "Downloading ${ARCHIVE} (${LABEL}) from ${REPO}..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt"

EXPECTED="$(grep "  ${ARCHIVE}\$" "${TMP_DIR}/SHA256SUMS.txt" | awk '{print $1}')"
if [[ -z "$EXPECTED" ]]; then
  echo "Checksum entry for ${ARCHIVE} not found in SHA256SUMS.txt" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
else
  echo "Neither sha256sum nor shasum found; refusing unverified install." >&2
  exit 1
fi

if [[ "$ACTUAL" != "$EXPECTED" ]]; then
  echo "SHA-256 mismatch for ${ARCHIVE}: expected ${EXPECTED}, got ${ACTUAL}" >&2
  exit 1
fi

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"
mkdir -p "${INSTALL_DIR}"
install -m 0755 "${TMP_DIR}/vitna-local" "${INSTALL_DIR}/vitna-local"

echo "Installed $("${INSTALL_DIR}/vitna-local" --version) to ${INSTALL_DIR}/vitna-local"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "Add ${INSTALL_DIR} to PATH:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
echo "Next steps:"
echo "  vitna-local bench --pages 100 --concurrency 8"
echo "  vitna-local init --dry-run"
echo "  vitna-local serve"
