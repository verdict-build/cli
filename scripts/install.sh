#!/usr/bin/env sh
# Verdict CLI installer (SHA-256 verified, installs to ~/.local/bin/verdict)
set -eu

download_file() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    if ! curl -fsSL "$url" -o "$dest"; then
      return 1
    fi
  elif command -v wget >/dev/null 2>&1; then
    if ! wget -qO "$dest" "$url"; then
      return 1
    fi
  else
    echo "Error: install curl or wget, then run this script again." >&2
    exit 1
  fi
}

main() {
  REPO="${VERDICT_RELEASE_REPO:-verdict-build/cli}"
  INSTALL_DIR="${VERDICT_INSTALL_DIR:-$HOME/.local/bin}"
  VERSION="${VERDICT_VERSION:-latest}"

  # Expand leading ~ so VERDICT_INSTALL_DIR='~/bin' installs into $HOME/bin instead of ./~/bin
  case "$INSTALL_DIR" in
    "~") INSTALL_DIR="$HOME" ;;
    "~/"*) INSTALL_DIR="${HOME}/${INSTALL_DIR#\~/}" ;;
  esac
  INSTALL_DIR="${INSTALL_DIR%/}"

  OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
  ARCH="$(uname -m)"

  case "$OS" in
    darwin) OS="darwin" ;;
    linux)  OS="linux" ;;
    mingw*|msys*|cygwin*)
      echo "Error: Verdict does not run on native Windows. Install it in WSL2." >&2
      exit 1
      ;;
    *) echo "Error: there is no release for the system $OS." >&2; exit 1 ;;
  esac

  case "$ARCH" in
    arm64|aarch64) ARCH="arm64" ;;
    x86_64|amd64)  ARCH="x86_64" ;;
    *) echo "Error: there is no release for the architecture $ARCH." >&2; exit 1 ;;
  esac

  ASSET="verdict-${OS}-${ARCH}"

  if [ "$VERSION" = "latest" ]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
  else
    case "$VERSION" in
      v*) TAG="$VERSION" ;;
      *)  TAG="v${VERSION}" ;;
    esac
    BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
  fi

  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "$TMP_DIR"' EXIT

  echo "Downloading ${ASSET}..."
  if ! download_file "${BASE_URL}/${ASSET}" "${TMP_DIR}/${ASSET}"; then
    echo "Error: could not download ${BASE_URL}/${ASSET}. Check your network and the version." >&2
    exit 1
  fi
  if ! download_file "${BASE_URL}/SHA256SUMS.txt" "${TMP_DIR}/SHA256SUMS.txt"; then
    echo "Error: could not download ${BASE_URL}/SHA256SUMS.txt. Check your network." >&2
    exit 1
  fi

  EXPECTED="$(awk -v f="$ASSET" '$2 == f || $2 == ("*" f) || $2 == ("./" f) { print tolower($1); exit }' "${TMP_DIR}/SHA256SUMS.txt")"
  if [ -z "$EXPECTED" ]; then
    echo "Error: the release has no checksum for ${ASSET}. Nothing was installed." >&2
    exit 1
  fi

  if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL="$(sha256sum "${TMP_DIR}/${ASSET}" | awk '{print tolower($1)}')"
  elif command -v shasum >/dev/null 2>&1; then
    ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ASSET}" | awk '{print tolower($1)}')"
  else
    echo "Error: install sha256sum or shasum to check the download." >&2
    exit 1
  fi

  if [ "$ACTUAL" != "$EXPECTED" ]; then
    echo "Error: the checksum of ${ASSET} is wrong (expected ${EXPECTED}, got ${ACTUAL}). Nothing was installed." >&2
    exit 1
  fi

  mkdir -p "$INSTALL_DIR"
  chmod +x "${TMP_DIR}/${ASSET}"
  VER="$("${TMP_DIR}/${ASSET}" --version 2>/dev/null || true)"
  if [ -z "$VER" ]; then
    echo "Error: ${ASSET} does not start on this machine. Nothing was installed." >&2
    exit 1
  fi
  mv "${TMP_DIR}/${ASSET}" "${INSTALL_DIR}/verdict"

  echo "Installed ${VER} to ${INSTALL_DIR}/verdict"
  case ":$PATH:" in
    *":${INSTALL_DIR}:"*|*":${INSTALL_DIR}/:"*) ;;
    *)
      case "${SHELL:-}" in
        *fish*)
          echo "Add ${INSTALL_DIR} to your PATH:"
          echo "  fish_add_path ${INSTALL_DIR}"
          ;;
        *bash*)
          PROFILE="$HOME/.bashrc"
          [ "$OS" = "darwin" ] && PROFILE="$HOME/.bash_profile"
          echo "Add ${INSTALL_DIR} to your PATH:"
          echo "  echo 'export PATH=\"${INSTALL_DIR}:\$PATH\"' >> ${PROFILE} && export PATH=\"${INSTALL_DIR}:\$PATH\""
          ;;
        *)
          PROFILE="$HOME/.zshrc"
          echo "Add ${INSTALL_DIR} to your PATH:"
          echo "  echo 'export PATH=\"${INSTALL_DIR}:\$PATH\"' >> ${PROFILE} && export PATH=\"${INSTALL_DIR}:\$PATH\""
          ;;
      esac
      ;;
  esac
  printf '%s\n' 'Next: run `verdict login` to sign in.'
}

main "$@"
