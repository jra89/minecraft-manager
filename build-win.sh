#!/usr/bin/env bash
# Build MC Manager for Windows (x86_64) from Linux and package it.
#
# Output (in dist/):
#   dist/windows/                         the app folder (exe + icon + README)
#   dist/MCManager-<ver>-windows-x64.zip  portable zip of that folder
#   dist/MCManager-Setup-<ver>.exe        the installer (NSIS)
#   dist/SHA256SUMS.txt
#
# Needs: cargo/rustup, a mingw-w64 cross toolchain and NSIS (makensis).
# Missing mingw-w64 / NSIS are fetched automatically into .tools/ (project
# local, no root) on Debian/Ubuntu via `apt-get download` + `dpkg -x`.
# Tools already on PATH are used as they are.
#
# Usage: ./build-win.sh [--skip-build] [--no-installer] [--no-zip]
#                       [--no-bootstrap] [-h|--help]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"

TARGET=x86_64-pc-windows-gnu
TOOLS="$ROOT/.tools"
DIST="$ROOT/dist"
APP_DIR="$DIST/windows"
NSI="$ROOT/installer/windows/mc-manager.nsi"

SKIP_BUILD=0
MAKE_INSTALLER=1
MAKE_ZIP=1
BOOTSTRAP=1

for arg in "$@"; do
  case "$arg" in
    --skip-build)   SKIP_BUILD=1 ;;
    --no-installer) MAKE_INSTALLER=0 ;;
    --no-zip)       MAKE_ZIP=0 ;;
    --no-bootstrap) BOOTSTRAP=0 ;;
    -h|--help)      sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $arg (see --help)" >&2; exit 2 ;;
  esac
done

step() { printf '\n\033[1;32m==>\033[0m \033[1m%s\033[0m\n' "$*"; }
info() { printf '    %s\n' "$*"; }
die()  { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

VERSION="$(sed -n 's/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml | head -n1)"
[[ -n "$VERSION" ]] || die "could not read version from Cargo.toml"
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
  || die "version '$VERSION' must be MAJOR.MINOR.PATCH for the installer"

# Download Debian packages and unpack them (no root) into $1.
fetch_debs() {
  local dest="$1"; shift
  command -v apt-get >/dev/null && command -v dpkg >/dev/null \
    || die "apt-get/dpkg not available; install these yourself: $*"
  local dl="$TOOLS/debs/$(basename "$dest")"
  mkdir -p "$dl" "$dest"
  info "downloading: $*"
  (cd "$dl" && apt-get download "$@" >/dev/null) \
    || die "apt-get download failed for: $*"
  for pkg in "$@"; do
    dpkg -x "$(ls "$dl"/"${pkg}"_*.deb | head -n1)" "$dest"
  done
}

# ---------------------------------------------------------------- toolchain
step "Checking toolchain"
command -v cargo >/dev/null || die "cargo not found (install Rust from https://rustup.rs)"
if command -v rustup >/dev/null; then
  if ! rustup target list --installed | grep -qx "$TARGET"; then
    info "adding rust target $TARGET"
    rustup target add "$TARGET"
  fi
fi
info "cargo: $(cargo --version)"

if [[ $SKIP_BUILD -eq 0 ]]; then
  [[ -d "$TOOLS/mingw64/usr/bin" ]] && export PATH="$TOOLS/mingw64/usr/bin:$PATH"
  if ! command -v x86_64-w64-mingw32-gcc >/dev/null \
     || ! command -v x86_64-w64-mingw32-windres >/dev/null; then
    [[ $BOOTSTRAP -eq 1 ]] || die "mingw-w64 cross toolchain not found (x86_64-w64-mingw32-gcc/windres)"
    info "mingw-w64 not found, fetching into .tools/mingw64"
    # mingw-w64-common is essential: the -dev package's headers are
    # symlinks into it.
    fetch_debs "$TOOLS/mingw64" binutils-mingw-w64-x86-64 \
      gcc-mingw-w64-x86-64-posix g++-mingw-w64-x86-64-posix \
      mingw-w64-x86-64-dev mingw-w64-common
    for t in gcc g++; do
      ln -sf "x86_64-w64-mingw32-$t-posix" "$TOOLS/mingw64/usr/bin/x86_64-w64-mingw32-$t"
    done
    export PATH="$TOOLS/mingw64/usr/bin:$PATH"
  fi
  info "mingw: $(command -v x86_64-w64-mingw32-gcc)"
fi

MAKENSIS=""
if [[ $MAKE_INSTALLER -eq 1 ]]; then
  if command -v makensis >/dev/null; then
    MAKENSIS="$(command -v makensis)"
  else
    if [[ ! -x "$TOOLS/nsis/usr/bin/makensis" ]]; then
      [[ $BOOTSTRAP -eq 1 ]] || die "makensis not found (install NSIS, e.g. apt install nsis)"
      info "makensis not found, fetching into .tools/nsis"
      fetch_debs "$TOOLS/nsis" nsis nsis-common
    fi
    MAKENSIS="$TOOLS/nsis/usr/bin/makensis"
    # A dpkg -x'd NSIS lives outside /usr/share/nsis; point it at its data.
    export NSISDIR="$TOOLS/nsis/usr/share/nsis"
  fi
  info "makensis: $MAKENSIS ($("$MAKENSIS" -VERSION))"
fi

# ---------------------------------------------------------------- build
EXE="$ROOT/target/$TARGET/release/mc-manager.exe"
if [[ $SKIP_BUILD -eq 0 ]]; then
  step "Building mc-manager $VERSION for $TARGET (release)"
  cargo build --release --locked --target "$TARGET" --bin mc-manager
  # Smaller exe; symbols are of no use to end users.
  x86_64-w64-mingw32-strip "$EXE" 2>/dev/null || true
fi
[[ -f "$EXE" ]] || die "$EXE not found (run without --skip-build)"
head -c2 "$EXE" | grep -q MZ || die "$EXE is not a Windows executable"

# ---------------------------------------------------------------- assemble
step "Assembling $APP_DIR"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR"
cp "$EXE" "$APP_DIR/mc-manager.exe"
cp assets/icon/icon.ico assets/icon/icon.png "$APP_DIR/"
cp README.md "$APP_DIR/"
info "$(du -h "$APP_DIR/mc-manager.exe" | cut -f1)  mc-manager.exe"

ARTIFACTS=()

if [[ $MAKE_ZIP -eq 1 ]]; then
  step "Creating portable zip"
  ZIP="$DIST/MCManager-$VERSION-windows-x64.zip"
  rm -f "$ZIP"
  if command -v zip >/dev/null; then
    (cd "$DIST" && zip -qr9 "$ZIP" windows)
  elif command -v python3 >/dev/null; then
    python3 -I - "$DIST" "$ZIP" <<'EOF'
import os, sys, zipfile
dist, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for base, _, files in os.walk(os.path.join(dist, "windows")):
        for f in sorted(files):
            p = os.path.join(base, f)
            z.write(p, os.path.relpath(p, dist).replace(os.sep, "/"))
EOF
  else
    die "need zip or python3 to create the zip (or pass --no-zip)"
  fi
  ARTIFACTS+=("$ZIP")
fi

if [[ $MAKE_INSTALLER -eq 1 ]]; then
  step "Building installer"
  SETUP="$DIST/MCManager-Setup-$VERSION.exe"
  rm -f "$SETUP"
  "$MAKENSIS" -V2 -INPUTCHARSET UTF8 \
    "-DAPP_VERSION=$VERSION" "-DSRC_DIR=$APP_DIR" "-DOUT_FILE=$SETUP" \
    "$NSI"
  [[ -f "$SETUP" ]] || die "makensis did not produce $SETUP"
  ARTIFACTS+=("$SETUP")
fi

if [[ ${#ARTIFACTS[@]} -gt 0 ]]; then
  (cd "$DIST" && sha256sum "${ARTIFACTS[@]##*/}" > SHA256SUMS.txt)
fi

step "Done"
info "app folder: ${APP_DIR#$ROOT/}/"
for a in "${ARTIFACTS[@]}"; do
  info "$(du -h "$a" | cut -f1)  ${a#$ROOT/}"
done
