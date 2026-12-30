#!/usr/bin/env bash
# Assemble the release folder: one self-contained file per platform.
#
#   Linux    -> TinyDict_<ver>_amd64.AppImage   single file, resources inside
#   Windows  -> TinyDict_<ver>_x64.exe          portable, models embedded
#   macOS    -> TinyDict_<ver>_<arch>.zip       TinyDict.app zipped per arch
#
# Run scripts/build-all.sh first. Output goes to release/ (gitignored); upload
# the files as Git/GitHub release assets rather than committing the binaries.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(grep -m1 '^version' "$ROOT/Cargo.toml" | cut -d'"' -f2)"
DIST="$ROOT/dist"
REL="$ROOT/release"

command -v zip >/dev/null 2>&1 || { echo "Not found: zip. Install: sudo apt-get install zip" >&2; exit 1; }

rm -rf "$REL"
mkdir -p "$REL"

# ---- Linux: the AppImage is already a single self-contained file.
shopt -s nullglob
apps=( "$DIST"/*.AppImage )
shopt -u nullglob
[ "${#apps[@]}" -ge 1 ] || { echo "missing AppImage in $DIST (run build-all.sh first)" >&2; exit 1; }
cp "${apps[0]}" "$REL/"
echo "  -> $(basename "${apps[0]}")  (Linux)"

# ---- Windows: the portable exe carries the models (embedded-models feature).
exe="$DIST/TinyDict_${VERSION}_x64.exe"
[ -f "$exe" ] || { echo "missing $exe (run build-all.sh first)" >&2; exit 1; }
exe_size=$(stat -c%s "$exe")
[ "$exe_size" -ge 30000000 ] || echo "  WARNING: $exe is $exe_size bytes; models may NOT be embedded" >&2
cp "$exe" "$REL/"
echo "  -> TinyDict_${VERSION}_x64.exe  (Windows, self-contained)"

# ---- macOS: zip each .app (no universal binary possible from a Linux host).
# Stage a copy named TinyDict.app so the bundle extracts under the standard
# name; the zip filename already identifies the arch.
for arch in x86_64 aarch64; do
  app="$DIST/TinyDict_${arch}.app"
  [ -d "$app" ] || { echo "missing $app (run build-all.sh first)" >&2; exit 1; }
  stage="$ROOT/target/macos-stage-$arch"
  rm -rf "$stage"
  mkdir -p "$stage"
  cp -a "$app" "$stage/TinyDict.app"
  ( cd "$stage" && zip -qry "$REL/TinyDict_${VERSION}_${arch}.zip" "TinyDict.app" )
  rm -rf "$stage"
  echo "  -> TinyDict_${VERSION}_${arch}.zip  (macOS $arch)"
done

# ---- Windows dependency: WebView2 runtime installer.
# The portable exe needs the WebView2 runtime, which is not present on every
# Windows machine. Microsoft's Evergreen Bootstrapper is a tiny (~2 MB)
# redistributable stub that installs the latest runtime (needs internet).
# Cached in third_party/webview2/ (gitignored); downloaded on first use.
WV2_DIR="$ROOT/third_party/webview2"
WV2="$WV2_DIR/MicrosoftEdgeWebview2Setup.exe"
if [ ! -s "$WV2" ]; then
  echo "==> Fetching WebView2 Evergreen Bootstrapper"
  mkdir -p "$WV2_DIR"
  curl -sSL --fail -o "$WV2" "https://go.microsoft.com/fwlink/p/?LinkId=2124703" \
    || { echo "WebView2 bootstrapper download failed - see https://developer.microsoft.com/en-us/microsoft-edge/webview2/" >&2; exit 1; }
fi
cp "$WV2" "$REL/"
echo "  -> MicrosoftEdgeWebview2Setup.exe  (WebView2 runtime installer, Windows)"

echo ""
echo "Release files in $REL:"
ls -lh "$REL"