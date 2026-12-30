#!/usr/bin/env bash
# Build TinyDict for ALL platforms from a Linux host (cross-compilation).
# See CROSS-BUILD.md for the full story and per-platform details.
#
# Usage:
#   ./scripts/build-all.sh                          # everything: linux + windows + macos
#   TARGETS=linux,windows ./scripts/build-all.sh    # subset: linux | windows | macos
#   SKIP_MODELS=1 ./scripts/build-all.sh            # skip the model download check
#   OUT=dist ./scripts/build-all.sh                 # artifacts directory (default: dist/)
#
# Setup for a new machine: CROSS-BUILD.md section 0.
#
# Note: code signing is NOT possible from Linux (see SIGNING.md) - Windows
# artifacts will trigger SmartScreen warnings, macOS artifacts are blocked by
# Gatekeeper until signed on a Mac.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGETS="${TARGETS:-linux,windows,macos}"
SKIP_MODELS="${SKIP_MODELS:-0}"
OUT="${OUT:-$ROOT/dist}"

need() { command -v "$1" >/dev/null 2>&1 || { echo "Not found: $1. $2" >&2; exit 1; }; }
need cargo "Install Rust: https://rustup.rs"
need rustup "Install rustup: https://rustup.rs"

# Tauri CLI: prefer "cargo tauri"; fall back to the standalone "tauri"
# (npm package @tauri-apps/cli ships the same CLI without the cargo wrapper).
if command -v cargo-tauri >/dev/null 2>&1; then
  TAURI=(cargo tauri)
elif command -v tauri >/dev/null 2>&1; then
  TAURI=(tauri)
else
  echo "Not found: tauri CLI. Install: cargo install tauri-cli --version \"^2\" or npm i -g @tauri-apps/cli" >&2
  exit 1
fi

VERSION="$(grep -m1 '^version' "$ROOT/Cargo.toml" | cut -d'"' -f2)"
mkdir -p "$OUT"

has_target() { # $1: rust target triple
  rustup target list --installed 2>/dev/null | grep -q "$1"
}

ensure_targets() { # $@: triples
  for t in "$@"; do
    has_target "$t" || { echo "==> rustup target add $t"; rustup target add "$t"; }
  done
}

want() { [[ ",$TARGETS," == *",$1,"* ]]; }

# ---------------------------------------------------------------- 0. models
if [ "$SKIP_MODELS" != "1" ]; then
  if [ -z "$(ls "$ROOT"/models/*.gz 2>/dev/null)" ]; then
    echo "==> Fetching models (scripts/fetch-models.sh)"
    bash "$ROOT/scripts/fetch-models.sh"
  else
    echo "==> Models already present in models/"
  fi
  # espeak-data.tgz is not a download: it is built by scripts/espeak-gen
  # (tauri.conf.json bundles it as a resource, so every build needs it).
  if [ ! -f "$ROOT/models/espeak-data.tgz" ]; then
    echo "==> Building espeak-ng data (scripts/fetch-espeak-data.sh)"
    bash "$ROOT/scripts/fetch-espeak-data.sh"
  fi
fi

# ---------------------------------------------------------------- 1. linux
build_linux() {
  echo "==> [linux] native build (deb, rpm, AppImage)"
  ( cd "$ROOT/src-tauri" && "${TAURI[@]}" build )
  local bdir="$ROOT/target/release/bundle"
  local f
  for f in "$bdir"/deb/*.deb "$bdir"/rpm/*.rpm "$bdir"/*.AppImage* "$bdir"/appimage/*.AppImage* "$bdir"/pacman/*.tar.gz; do
    if [ -e "$f" ]; then
      cp "$f" "$OUT/" && echo "  -> $OUT/$(basename "$f")"
    fi
  done
}

# ---------------------------------------------------------------- 2. windows
build_windows() {
  need cargo-xwin "Install: cargo install cargo-xwin (CROSS-BUILD.md section 0)"
  need zig "Install zig 0.14.1 (CROSS-BUILD.md section 0)"
  need clang-cl "Install the shim: sudo cp scripts/clang-cl-shim.sh /usr/local/bin/clang-cl (CROSS-BUILD.md section 1.2)"
  need llvm-rc "Install: sudo apt-get install llvm (tauri-winres compiles the .rc on Linux)"
  need makensis "Install NSIS: sudo apt-get install nsis (needed by 'cargo tauri bundle')"
  # NSIS 3.08 (Debian 12) lacks Win/RestartManager.nsh, required by tauri-bundler >= 2.10.
  if [ -d /usr/share/nsis/Include ] && [ ! -f /usr/share/nsis/Include/Win/RestartManager.nsh ]; then
    echo "==> Fetching NSIS RestartManager.nsh (missing in Debian's nsis 3.08)"
    local url="https://raw.githubusercontent.com/nsis-dev/nsis/master/Include/Win/RestartManager.nsh"
    local dst="/usr/share/nsis/Include/Win/RestartManager.nsh"
    if curl -sSL --fail -o "$dst" "$dst" 2>/dev/null \
       || { command -v sudo >/dev/null 2>&1 && sudo curl -sSL --fail -o "$dst" "$url"; }; then
      echo "  OK"
    else
      echo "  (download failed - bundling may fail; see CROSS-BUILD.md section 1.3)" >&2
    fi
  fi

  ensure_targets x86_64-pc-windows-msvc

  echo "==> [windows] cargo xwin build (MSVC, static CRT, embedded models)"
  ( cd "$ROOT/src-tauri" \
    && XWIN_ARCH=x86_64 RUSTFLAGS="-C target-feature=+crt-static" \
       cargo xwin build -p tinydict --release --target x86_64-pc-windows-msvc \
       --features embedded-models )
  # Copy the self-contained portable exe right away. The models are embedded
  # (embedded-models feature), so this single file is the whole Windows
  # release. Done before bundling in case the bundler recompiles the binary.
  local exe="$ROOT/target/x86_64-pc-windows-msvc/release/tinydict.exe"
  [ -e "$exe" ] && cp "$exe" "$OUT/TinyDict_${VERSION}_x64.exe" \
    && echo "  -> $OUT/TinyDict_${VERSION}_x64.exe (self-contained)"
  echo "==> [windows] cargo tauri bundle"
  ( cd "$ROOT/src-tauri" && "${TAURI[@]}" bundle -t x86_64-pc-windows-msvc --features embedded-models )

  local bdir="$ROOT/target/x86_64-pc-windows-msvc/release/bundle"
  local f
  for f in "$bdir"/nsis/*setup*.exe "$bdir"/msi/*.msi; do
    if [ -e "$f" ]; then
      cp "$f" "$OUT/" && echo "  -> $OUT/$(basename "$f")"
    fi
  done
  # No model files copied beside the portable exe: with embedded-models the
  # models live inside the binary, so the exe is one self-contained file.
}

# ---------------------------------------------------------------- 3. macos
build_macos() {
  need zig "Install zig 0.14.1 (CROSS-BUILD.md section 0)"
  ensure_targets x86_64-apple-darwin aarch64-apple-darwin

  # zigcc.sh handles both C compilation (CC_*) and linking (CARGO_TARGET_*_LINKER);
  # without the linker override rustc falls back to the host gcc and fails on
  # -framework/-arch (CROSS-BUILD.md section 2).
  export CC_x86_64_apple_darwin="$ROOT/scripts/zigcc.sh"
  export CC_aarch64_apple_darwin="$ROOT/scripts/zigcc.sh"
  export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER="$ROOT/scripts/zigcc.sh"
  export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER="$ROOT/scripts/zigcc.sh"

  local t
  for t in x86_64-apple-darwin aarch64-apple-darwin; do
    echo "==> [macos] $t"
    ( cd "$ROOT/src-tauri" && "${TAURI[@]}" build --target "$t" )
    local arch="${t%%-*}"
    local tmp="$OUT/${arch}tmp"
    bash "$ROOT/scripts/make-appbundle.sh" \
      "$ROOT/target/$t/release/tinydict" "$arch" "$tmp"
    local app="$OUT/TinyDict_${arch}.app"
    rm -rf "$app"
    mv "$tmp/TinyDict.app" "$app"
    rm -rf "$tmp"
    echo "  -> $app"
  done
  echo "  (no .dmg: tauri-bundler cannot create it on Linux - CROSS-BUILD.md section 2)"
}

# ---------------------------------------------------------------- run
if want linux;   then build_linux;   else echo "==> Skipping linux";   fi
if want windows; then build_windows; else echo "==> Skipping windows"; fi
if want macos;   then build_macos;   else echo "==> Skipping macos";   fi

echo ""
echo "Artifacts in $OUT:"
ls -1 "$OUT" | sed 's/^/  /'
echo ""
echo "Unsigned (signing requires Windows/macOS hosts - see SIGNING.md):"
echo "  Windows: SmartScreen will warn; macOS: Gatekeeper blocks until signed."