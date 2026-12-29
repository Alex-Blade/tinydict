#!/usr/bin/env bash
# clang-cl shim on top of `zig cc` for Windows cross-compilation (cc-rs/embed-resource).
# Converts cl-compatible flags and target triplets into the form zig understands:
#   /imsvc X -> -imsvc X,  /D... -> -D...,  /I... -> -I...,  /TP -> -TP
#   --target=x86_64-pc-windows-msvc -> --target=x86_64-windows-msvc (zig doesn't know "pc-")
set -euo pipefail

ZIG="${ZIG:-zig}"
args=()

while [ $# -gt 0 ]; do
  a="$1"
  case "$a" in
    --target=*|-target)
      if [ "$1" = "-target" ]; then
        shift
        t="${1#--target=}"; t="${t/-pc-windows/-windows}"
        args+=("-target" "$t")
      else
        t="${a#--target=}"; t="${t/-pc-windows/-windows}"
        args+=("--target=$t")
      fi
      ;;
    /imsvc*)
      # zig doesn't accept -imsvc; for preprocessing .rc files its built-in
      # Windows headers are enough — just drop the path.
      v="${a#/imsvc}"
      if [ -z "$v" ]; then
        shift  # value as a separate argument — skip it
      fi
      ;;
    /D*)  args+=("-${a}") ;;
    /I*)  args+=("-${a}") ;;
    /TP|/nologo|/TC|/TM) args+=("-${a#/}") ;;
    *)    args+=("$a") ;;
  esac
  shift
done

exec "$ZIG" cc "${args[@]}"
