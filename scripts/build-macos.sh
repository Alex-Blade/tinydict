#!/usr/bin/env bash
# Build TinyDict on a macOS host (universal binary) + signing + notarization.
#
# Usage:
#   ./scripts/build-macos.sh                                  # build only
#   UNIVERSAL=0 ./scripts/build-macos.sh                      # separate x86_64 + aarch64 builds
#   SIGN=1 ./scripts/build-macos.sh                           # + signing (identity from keychain)
#   IDENTITY="Developer ID Application: Your Name (TEAMID)" SIGN=1 ./scripts/build-macos.sh
#
# Notarization (Tauri does it itself if credentials are present in the env):
#   APPLE_ID=you@mail.com APPLE_PASSWORD=abcd-efgh-ijkl-mnop SIGN=1 ./scripts/build-macos.sh
#   # or an App Store Connect API key:
#   APPLE_API_KEY=/path/AuthKey_XXXXXXXXXX.p8 APPLE_API_ISSUER=xxxxxxxx-....-.... SIGN=1 ./scripts/build-macos.sh
#
# Requires: Rust (targets x86_64-apple-darwin + aarch64-apple-darwin),
#   Xcode Command Line Tools (xcode-select --install), Apple Developer Program
#   ($99/year) for signing/notarization — see SIGNING.md.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UNIVERSAL="${UNIVERSAL:-1}"
SIGN="${SIGN:-0}"
IDENTITY="${IDENTITY:-}"
OUT="$ROOT/dist"

need() { command -v "$1" >/dev/null 2>&1 || { echo "Not found: $1. $2" >&2; exit 1; }; }
need cargo "Install Rust: https://rustup.rs"
need xcode-select "Install Xcode Command Line Tools: xcode-select --install"
xcode-select -p >/dev/null 2>&1 || { echo "Xcode CLT not selected: sudo xcode-select --install" >&2; exit 1; }

for t in x86_64-apple-darwin aarch64-apple-darwin; do
  rustup target list --installed 2>/dev/null | grep -q "$t" || rustup target add "$t"
done

cd "$ROOT/src-tauri"

# Config override for signing (identity from keychain/parameter).
CONFIG_ARGS=()
if [ "$SIGN" = "1" ] && [ -n "$IDENTITY" ]; then
  CONFIG_ARGS=(-c "{\"bundle\":{\"macos\":{\"signing_identity\":\"$IDENTITY\"}}}")
  echo "Signing: identity=\"$IDENTITY\""
fi

# Notarization: the Tauri bundler does it itself if it sees credentials in the env
# (APPLE_ID+APPLE_PASSWORD or APPLE_API_KEY+APPLE_API_ISSUER).
if [ -n "${APPLE_ID:-}" ] || [ -n "${APPLE_API_KEY:-}" ]; then
  echo "Notarization: credentials found in env — Tauri will sign+notarize+staple."
fi

build_one() { # $1: target (universal-apple-darwin | x86_64-apple-darwin | aarch64-apple-darwin)
  echo "==> Building: $1"
  cargo tauri build --target "$1" "${CONFIG_ARGS[@]}"
}

mkdir -p "$OUT"

if [ "$UNIVERSAL" = "1" ]; then
  build_one universal-apple-darwin
else
  build_one x86_64-apple-darwin
  build_one aarch64-apple-darwin
fi

# ---------------------------------------------------------------- artifacts
copy_artifacts() { # $1: target directory (e.g. universal-apple-darwin)
  local tdir="$ROOT/target/$1/release/bundle"
  local dmg app
  dmg="$(find "$tdir/dmg" -name '*.dmg' 2>/dev/null | head -1)"
  app="$(find "$tdir/macos" -name '*.app' -maxdepth 1 2>/dev/null | head -1)"
  [ -n "$dmg" ] && cp "$dmg" "$OUT/" && echo "  → $OUT/$(basename "$dmg")"
  if [ -n "$app" ]; then
    rm -rf "$OUT/$(basename "$app")"
    cp -R "$app" "$OUT/"
    echo "  → $OUT/$(basename "$app")"
  fi
  [ -z "$dmg" ] && [ -z "$app" ] && echo "  (no artifacts found in $tdir)" >&2
}

if [ "$UNIVERSAL" = "1" ]; then
  echo "Artifacts (universal):"
  copy_artifacts universal-apple-darwin
else
  echo "Artifacts:"
  copy_artifacts x86_64-apple-darwin
  copy_artifacts aarch64-apple-darwin
fi

# ---------------------------------------------------------------- verification
verify_app() { # $1: path to the .app
  local app="$1"
  codesign --verify --deep --strict "$app" && echo "  codesign: OK ($app)"
  spctl -a -vv "$app" 2>&1 | head -2 || true
  local dmg
  dmg="$(find "$OUT" -name '*.dmg' -newer "$ROOT/Cargo.toml" 2>/dev/null | head -1)"
  [ -n "$dmg" ] && { stapler validate "$dmg" 2>/dev/null && echo "  stapler: OK ($dmg)" || echo "  stapler: not notarized/not stapled"; }
}

for app in "$OUT"/TinyDict*.app; do
  [ -e "$app" ] && verify_app "$app"
done

echo "Done. Artifacts in $OUT"
