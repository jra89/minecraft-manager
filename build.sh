#!/usr/bin/env bash
# Build MC Manager for Windows and Linux (x64) on Linux and package it.
#
# Output (in dist/):
#   MCManager-Setup-<ver>.exe          the Windows installer (NSIS)
#   MCManager-<ver>-windows-x64.zip    portable Windows folder
#   MCManager-<ver>-linux-x64.tar.gz   Linux folder with install.sh
#   SHA256SUMS.txt
#   windows/, linux/                   the unpacked app folders
#
# When everything was built and the version in Cargo.toml is newer than the
# latest GitHub release, it offers to publish these files as a new release.
# That needs the GitHub CLI (gh), logged in, and the commit pushed.
#
# Needs: cargo/rustup, a mingw-w64 cross toolchain and NSIS (makensis).
# Missing mingw-w64 / NSIS are fetched automatically into .tools/ (project
# local, no root) on Debian/Ubuntu via `apt-get download` + `dpkg -x`.
# With cargo-zigbuild and zig on PATH, the Linux build also runs on systems
# older than this one (glibc 2.28).
#
# Usage: ./build.sh [--no-windows] [--no-linux] [--skip-build] [--no-installer]
#                   [--no-zip] [--no-bootstrap] [--no-release] [-h|--help]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"

TARGET=x86_64-pc-windows-gnu
TOOLS="$ROOT/.tools"
DIST="$ROOT/dist"
APP_DIR="$DIST/windows"
LINUX_TARGET=x86_64-unknown-linux-gnu
LINUX_GLIBC=2.28
LINUX_DIR="$DIST/linux/mc-manager"
NSI="$ROOT/installer/windows/mc-manager.nsi"

WINDOWS=1
LINUX=1
RELEASE=1
SKIP_BUILD=0
MAKE_INSTALLER=1
MAKE_ZIP=1
BOOTSTRAP=1

for arg in "$@"; do
  case "$arg" in
    --no-windows)   WINDOWS=0 ;;
    --no-linux)     LINUX=0 ;;
    --no-release)   RELEASE=0 ;;
    --skip-build)   SKIP_BUILD=1 ;;
    --no-installer) MAKE_INSTALLER=0 ;;
    --no-zip)       MAKE_ZIP=0 ;;
    --no-bootstrap) BOOTSTRAP=0 ;;
    -h|--help)      sed -n '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "$0"; exit 0 ;;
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

[[ $WINDOWS -eq 1 || $LINUX -eq 1 ]] || die "nothing to build"
if [[ $WINDOWS -eq 0 ]]; then
  MAKE_INSTALLER=0
  MAKE_ZIP=0
fi

# The version is compiled in; with another one the app would offer itself as
# an update forever.
check_version() {
  grep -aqF "mc-manager/$VERSION" "$1" \
    || die "$1 is not version $VERSION (run without --skip-build)"
}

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
TARGETS=()
[[ $WINDOWS -eq 0 ]] || TARGETS+=("$TARGET")
[[ $LINUX -eq 0 ]] || TARGETS+=("$LINUX_TARGET")
if command -v rustup >/dev/null; then
  INSTALLED_TARGETS="$(rustup target list --installed)"
  for t in "${TARGETS[@]}"; do
    if ! grep -qx "$t" <<<"$INSTALLED_TARGETS"; then
      info "adding rust target $t"
      rustup target add "$t"
    fi
  done
fi
info "cargo: $(cargo --version)"

if [[ $WINDOWS -eq 1 && $SKIP_BUILD -eq 0 ]]; then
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
ARTIFACTS=()

if [[ $WINDOWS -eq 1 ]]; then
  EXE="$ROOT/target/$TARGET/release/mc-manager.exe"
  if [[ $SKIP_BUILD -eq 0 ]]; then
    step "Building mc-manager $VERSION for $TARGET (release)"
    cargo build --release --locked --target "$TARGET" --bin mc-manager
    # Smaller exe; symbols are of no use to end users.
    x86_64-w64-mingw32-strip "$EXE"
  fi
  [[ -f "$EXE" ]] || die "$EXE not found (run without --skip-build)"
  head -c2 "$EXE" | grep -q MZ || die "$EXE is not a Windows executable"
  check_version "$EXE"

  step "Assembling $APP_DIR"
  rm -rf "$APP_DIR"
  mkdir -p "$APP_DIR"
  cp "$EXE" "$APP_DIR/mc-manager.exe"
  cp assets/icon/icon.ico assets/icon/icon.png README.md "$APP_DIR/"
  info "$(du -h "$APP_DIR/mc-manager.exe" | cut -f1)  mc-manager.exe"
fi

if [[ $LINUX -eq 1 ]]; then
  BIN="$ROOT/target/$LINUX_TARGET/release/mc-manager"
  if [[ $SKIP_BUILD -eq 0 ]]; then
    step "Building mc-manager $VERSION for $LINUX_TARGET (release)"
    LINUX_BUILD=(--release --locked --bin mc-manager --config 'profile.release.strip=true')
    if command -v cargo-zigbuild >/dev/null && command -v zig >/dev/null; then
      cargo zigbuild "${LINUX_BUILD[@]}" --target "$LINUX_TARGET.$LINUX_GLIBC"
    else
      info "cargo-zigbuild/zig not found: the result needs a system as new as this one"
      cargo build "${LINUX_BUILD[@]}" --target "$LINUX_TARGET"
    fi
  fi
  [[ -f "$BIN" ]] || die "$BIN not found (run without --skip-build)"
  check_version "$BIN"

  step "Assembling $LINUX_DIR"
  rm -rf "$LINUX_DIR"
  mkdir -p "$LINUX_DIR"
  install -m 755 "$BIN" installer/linux/install.sh "$LINUX_DIR/"
  install -m 644 assets/icon/icon.png README.md "$LINUX_DIR/"
  TARBALL="$DIST/MCManager-$VERSION-linux-x64.tar.gz"
  tar -C "$DIST/linux" --owner=0 --group=0 --numeric-owner -czf "$TARBALL" mc-manager
  ARTIFACTS+=("$TARBALL")
fi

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
for a in "${ARTIFACTS[@]}"; do
  info "$(du -h "$a" | cut -f1)  ${a#"$ROOT"/}"
done

# ---------------------------------------------------------------- release
# GET $1 from the GitHub API of the project. Sets HTTP_STATUS and HTTP_BODY.
github_get() {
  local answer
  answer="$(curl -sS --max-time 20 -w '\n%{http_code}' \
    "https://api.github.com/repos/$REPO/$1")" || answer=$'\n000'
  HTTP_STATUS="${answer##*$'\n'}"
  HTTP_BODY="${answer%$'\n'*}"
}

offer_release() {
  local tag="v$VERSION" latest commit reply
  REPO="$(sed -n 's|^repository *= *"https://github.com/\([^"]*\)".*|\1|p' Cargo.toml)"
  [[ -n "$REPO" ]] || die "could not read the GitHub repository from Cargo.toml"

  step "Checking for a new release"
  github_get releases/latest
  case "$HTTP_STATUS" in
    200) latest="$(sed -n 's/.*"tag_name": *"v\{0,1\}\([^"]*\)".*/\1/p' <<<"$HTTP_BODY" | head -n1)" ;;
    404) latest="" ;;
    *) info "could not ask GitHub for the latest release (HTTP $HTTP_STATUS)"; return ;;
  esac
  if [[ -n "$latest" && "$(printf '%s\n' "$latest" "$VERSION" | sort -V | tail -n1)" == "$latest" ]]; then
    info "$VERSION is not newer than the latest release ($latest): nothing to publish"
    info "raise the version in Cargo.toml to publish your changes"
    return
  fi
  info "version $VERSION is new (latest release: ${latest:-none})"

  # The tag must point at the code these files were built from.
  if [[ -n "$(git status --porcelain)" ]]; then
    info "commit and push your changes, then run ./build.sh again to publish it"
    return
  fi
  commit="$(git rev-parse HEAD)"
  github_get "commits/$commit"
  if [[ "$HTTP_STATUS" != 200 ]]; then
    info "commit ${commit:0:7} is not on GitHub: push it, then run ./build.sh again to publish it"
    return
  fi
  if ! command -v gh >/dev/null || ! gh auth status >/dev/null 2>&1; then
    info "to publish it, install the GitHub CLI, run 'gh auth login', then ./build.sh again"
    return
  fi
  if [[ ! -t 0 ]]; then
    info "run ./build.sh in a terminal to publish it"
    return
  fi

  read -r -p "    Publish $tag with these files as a new release on $REPO? [y/N] " reply
  if [[ ! "$reply" =~ ^[Yy]([Ee][Ss])?$ ]]; then
    info "not published"
    return
  fi
  gh release create "$tag" --repo "$REPO" --target "$commit" \
    --title "MC Manager $VERSION" --generate-notes \
    "${ARTIFACTS[@]}" "$DIST/SHA256SUMS.txt"
}

# The app updates itself from the installer, the zip and the tarball, so a
# release always has all three, freshly built.
if [[ $RELEASE -eq 1 && $SKIP_BUILD -eq 0 && ${#ARTIFACTS[@]} -eq 3 ]]; then
  offer_release
fi
