#!/usr/bin/env bash
# `zig cc` wrapper for cross-compiling Objective-C/C for macOS from Linux.
# Converts the clang flags passed by cargo/rustc (cc-rs) into zig targets:
#   -arch x86_64|arm64  ->  -target <arch>-macos[.<version>]-none
#   -mmacosx-version-min=X  ->  part of -target
#   -isysroot <path>    ->  dropped (zig has its own libc++/stubs)
# Usage:
#   export CC_x86_64_apple_darwin=/path/to/scripts/zigcc.sh
#   export CC_aarch64_apple_darwin=/path/to/scripts/zigcc.sh
set -euo pipefail

ZIG="${ZIG:-zig}"
arch=""
ver=""
args=()

# extracts the architecture from the clang target (x86_64-apple-macosx, arm64-apple-ios, ...)
parse_triple() {
  case "$1" in
    x86_64*|amd64*) arch="x86_64" ;;
    aarch64*|arm64*) arch="aarch64" ;;
    *) echo "zigcc: unknown target: $1" >&2; exit 1 ;;
  esac
}

while [ $# -gt 0 ]; do
  case "$1" in
    -arch)
      shift
      parse_triple "$1"
      ;;
    -arch=*)
      parse_triple "${1#-arch=}"
      ;;
    --target=*|-target)
      [ "$1" = "-target" ] && { shift; }
      parse_triple "${1#--target=}"
      ;;
    -m64)
      arch="${arch:-x86_64}"
      ;;
    -m32)
      echo "zigcc: 32-bit targets are not supported" >&2; exit 1
      ;;
    -mmacosx-version-min=*)
      ver="${1#-mmacosx-version-min=}"
      ver="$(printf '%s' "$ver" | cut -d. -f1,2)"
      ;;
    -mmacos-version-min=*)
      ver="${1#-mmacos-version-min=}"
      ver="$(printf '%s' "$ver" | cut -d. -f1,2)"
      ;;
    -isysroot|-ipadrosysroot|-miphonesimulator-version-min|-iphoneos-version-min)
      shift
      ;;
    -isysroot*|-ipadrosysroot*|-miphonesimulator-version-min=*|-iphoneos-version-min=*)
      ;;
    *)
      args+=("$1")
      ;;
  esac
  shift
done

[ -n "$arch" ] || { echo "zigcc: -arch/--target not provided" >&2; exit 1; }
target="${arch}-macos"
[ -n "$ver" ] && target="${target}.${ver}"
target="${target}-none"

# For versioned targets (e.g. aarch64-macos.10.15) zig sometimes doesn't add the
# macOS system headers directory (objc/*.h, etc.) on its own — we add it explicitly.
# The path is derived from zig's own location.
zig_bin="$(command -v "$ZIG")"
zig_bin="$(readlink -f "$zig_bin")"
zig_lib="$(dirname "$zig_bin")/lib"
macos_inc="$zig_lib/libc/include/any-macos-any"

# Stubs for libiconv/libobjc and Apple frameworks (zig doesn't ship them):
# -L/-F pointing at the directories next to the script.
stub_dir="$(dirname "$(readlink -f "$0")")/macos-stubs"

exec "$ZIG" cc -target "$target" -isystem "$macos_inc" -L "$stub_dir" -F "$stub_dir/frameworks" \
  -Wl,-undefined,dynamic_lookup "${args[@]}"
