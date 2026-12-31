#!/usr/bin/env bash
# Build TinyDict on a macOS host (universal binary) + signing + notarization.
#
# Usage:
#   ./scripts/build-macos.sh                                  # build only (unsigned)
#   UNIVERSAL=0 ./scripts/build-macos.sh                      # separate x86_64 + aarch64 builds
#   SIGN=1 ./scripts/build-macos.sh                           # + signing (identity from keychain)
#   IDENTITY="Developer ID Application: Your Name (TEAMID)" SIGN=1 ./scripts/build-macos.sh
#
# Notarization (Tauri does it itself if credentials are present in the env).
# App Store Connect API key (recommended, works headless / in CI):
#   APPLE_API_KEY=XXXXXXXXXX APPLE_API_ISSUER=xxxxxxxx-....-.... \
#   APPLE_API_KEY_PATH=/path/AuthKey_XXXXXXXXXX.p8 SIGN=1 ./scripts/build-macos.sh
#   (APPLE_API_KEY is the Key ID, APPLE_API_KEY_PATH is the .p8 file — not the
#    other way round. The .p8 can be downloaded only once.)
# Apple ID (alternative):
#   APPLE_ID=you@mail.com APPLE_PASSWORD=abcd-efgh-ijkl-mnop APPLE_TEAM_ID=TEAMID \
#   SIGN=1 ./scripts/build-macos.sh
#   (APPLE_PASSWORD is an app-specific password, not the Apple ID password.)
#
# Requires: Rust (targets x86_64-apple-darwin + aarch64-apple-darwin),
#   Xcode Command Line Tools (xcode-select --install), Apple Developer Program
#   ($99/year) for signing/notarization — see SIGNING.md.
#
# Why this matters: a downloaded unsigned .app gets com.apple.quarantine and
# Gatekeeper blocks it ("damaged" / "developer cannot be verified"). Signing
# with Developer ID + notarization + stapling is the only way to ship it so
# users can open it without removing quarantine or disabling Gatekeeper.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# A freshly installed rustup lives in $HOME/.cargo/bin, but the shell
# that started this script may still have the pre-install PATH (the
# installer only edits rc files for future shells). Recover it here so
# `need cargo` below does not fail right after a rustup install.
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
  hash -r 2>/dev/null || true
fi
UNIVERSAL="${UNIVERSAL:-1}"
# TARGET=x86_64-apple-darwin (or aarch64-apple-darwin): build only that
# arch instead of both. Used by build-local-macos.sh on a native Mac.
TARGET="${TARGET:-}"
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

# Signing identity: Tauri honours APPLE_SIGNING_IDENTITY (overrides
# tauri.conf.json bundle.macos.signingIdentity, which is intentionally null).
if [ -n "$IDENTITY" ]; then
  export APPLE_SIGNING_IDENTITY="$IDENTITY"
  echo "Signing identity: $APPLE_SIGNING_IDENTITY"
fi
if [ "$SIGN" = "1" ]; then
  if [ -z "${APPLE_SIGNING_IDENTITY:-}" ]; then
    echo "SIGN=1 but no identity: set IDENTITY= or APPLE_SIGNING_IDENTITY," >&2
    echo "or put a Developer ID Application certificate in the keychain." >&2
    exit 1
  fi
  security find-identity -v -p codesigning | grep -F "$APPLE_SIGNING_IDENTITY" >/dev/null \
    || { echo "Identity not found in keychain: $APPLE_SIGNING_IDENTITY" >&2
         security find-identity -v -p codesigning >&2 || true; exit 1; }
fi

# Notarization credentials: fail early on a half-configured set instead of
# producing a signed-but-unnotarized .dmg that Gatekeeper still blocks.
if [ -n "${APPLE_API_KEY:-}" ] || [ -n "${APPLE_API_ISSUER:-}" ] || [ -n "${APPLE_API_KEY_PATH:-}" ]; then
  [ -n "${APPLE_API_KEY:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ] && [ -n "${APPLE_API_KEY_PATH:-}" ] \
    && [ -f "$APPLE_API_KEY_PATH" ] \
    || { echo "Notarization (API key) needs APPLE_API_KEY (Key ID), APPLE_API_ISSUER and APPLE_API_KEY_PATH (.p8 file)." >&2; exit 1; }
  echo "Notarization: App Store Connect API key — Tauri will sign+notarize+staple."
elif [ -n "${APPLE_ID:-}" ] || [ -n "${APPLE_PASSWORD:-}" ]; then
  [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_PASSWORD:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] \
    || { echo "Notarization (Apple ID) needs APPLE_ID, APPLE_PASSWORD (app-specific) and APPLE_TEAM_ID." >&2; exit 1; }
  echo "Notarization: Apple ID — Tauri will sign+notarize+staple."
elif [ "$SIGN" = "1" ]; then
  echo "Warning: SIGN=1 without notarization credentials — Gatekeeper will still block the .dmg." >&2
fi

cd "$ROOT/src-tauri"

build_one() { # $1: target (universal-apple-darwin | x86_64-apple-darwin | aarch64-apple-darwin)
  echo "==> Building: $1"
  cargo tauri build --target "$1"
}

mkdir -p "$OUT"

if [ -n "$TARGET" ]; then
  build_one "$TARGET"
elif [ "$UNIVERSAL" = "1" ]; then
  build_one universal-apple-darwin
else
  build_one x86_64-apple-darwin
  build_one aarch64-apple-darwin
fi

# ---------------------------------------------------------------- artifacts
copy_artifacts() { # $1: target directory (e.g. universal-apple-darwin)
  local tdir="$ROOT/target/$1/release/bundle"
  local dmg app
  # `|| true`: find returns 1 when $tdir/dmg (or macos) does not exist, and
  # with `set -euo pipefail` the assignment would abort the script here —
  # right after "Artifacts:", before any copy. Missing dmg is not fatal.
  dmg="$(find "$tdir/dmg" -maxdepth 1 -name '*.dmg' 2>/dev/null | head -1 || true)"
  app="$(find "$tdir/macos" -maxdepth 1 -name '*.app' 2>/dev/null | head -1 || true)"
  if [ -n "$dmg" ]; then
    cp "$dmg" "$OUT/"
    echo "  → $OUT/$(basename "$dmg")"
  fi
  if [ -n "$app" ]; then
    rm -rf "$OUT/$(basename "$app")"
    cp -R "$app" "$OUT/"
    echo "  → $OUT/$(basename "$app")"
  fi
  if [ -z "$dmg" ] && [ -z "$app" ]; then
    echo "  (no artifacts found in $tdir)" >&2
  fi
  # Explicit success: the trailing `&&` chain above used to return 1
  # whenever an artifact WAS found, and under `set -e` the caller died
  # right after "Artifacts:" — before anything was copied or installed.
  return 0
}

if [ -n "$TARGET" ]; then
  echo "Artifacts ($TARGET):"
  copy_artifacts "$TARGET"
elif [ "$UNIVERSAL" = "1" ]; then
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
  if [ "$SIGN" = "1" ]; then
    codesign --verify --deep --strict "$app" && echo "  codesign: OK ($app)"
    spctl -a -vv "$app" 2>&1 | head -2 || true
    local dmg
    dmg="$(find "$OUT" -name '*.dmg' -newer "$ROOT/Cargo.toml" 2>/dev/null | head -1)"
    if [ -n "$dmg" ]; then
      stapler validate "$dmg" && echo "  stapler: OK ($dmg)" \
        || { echo "  stapler: FAIL — .dmg is not notarized/stapled" >&2; return 1; }
    fi
  else
    echo "  unsigned build — Gatekeeper will block it on download (see SIGNING.md)"
  fi
}

for app in "$OUT"/TinyDict*.app; do
  [ -e "$app" ] && verify_app "$app"
done

echo "Done. Artifacts in $OUT"
