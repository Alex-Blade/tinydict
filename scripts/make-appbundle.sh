#!/usr/bin/env bash
# Builds a minimal macOS .app bundle from a cross-compiled binary
# (the tauri bundler cannot create .app bundles on a Linux host).
#
# Usage:
#   scripts/make-appbundle.sh <path_to_binary> <arch: x86_64|aarch64|universal> [out-dir]
#
# Example (universal bundle):
#   scripts/make-appbundle.sh target/x86_64-apple-darwin/release/tinydict x86_64 dist
#   scripts/make-appbundle.sh target/aarch64-apple-darwin/release/tinydict aarch64 dist
#   lipo -create -output ... (or the universal argument if both binaries are passed)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:?usage: make-appbundle.sh <binary> <x86_64|aarch64|universal> [out-dir]}"
ARCH="${2:?usage: make-appbundle.sh <binary> <x86_64|aarch64|universal> [out-dir]}"
OUT="${3:-$ROOT/dist}"

VERSION="$(grep -m1 '^version' "$ROOT/Cargo.toml" | cut -d'"' -f2)"
NAME="TinyDict"
IDENT="dev.tinydict.desktop"

APP="$OUT/$NAME.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BIN" "$APP/Contents/MacOS/tinydict"
chmod +x "$APP/Contents/MacOS/tinydict"
cp "$ROOT/src-tauri/icons/icon.icns" "$APP/Contents/Resources/icon.icns"
printf 'APPL????' > "$APP/Contents/PkgInfo"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleIdentifier</key><string>$IDENT</string>
  <key>CFBundleExecutable</key><string>tinydict</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <!-- 11.0, not 10.15: binaries cross-built with zig have minos 11.0 -->
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key>
  <string>TinyDict records audio from the microphone for offline speech recognition.</string>
</dict>
</plist>
EOF

# Models: copy the unpacked archives into Resources (bundle.rs looks for them in the
# app-data dir; in a .app without Tauri resources we place them alongside for compatibility).
for f in "$ROOT"/models/*.gz "$ROOT"/models/*.tgz; do
  [ -e "$f" ] && cp "$f" "$APP/Contents/Resources/"
done

echo "Done: $APP"
