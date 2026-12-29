#!/usr/bin/env bash
# Builds models/espeak-data.tgz — the espeak-ng data subset (~5 MiB gz) for
# the wake-word phonetic matching layer (en/ru/uk).
#
# The data comes from the espeak-ng Rust crate's own bundled copy (exact
# layout the crate expects), via scripts/espeak-gen. GPL-compatible: espeak-ng
# is GPL-3.0-or-later (same license as TinyDict).
set -euo pipefail

ROOT="$(dirname "$0")/.."
OUT="$ROOT/models/espeak-data.tgz"

cargo run --release --manifest-path "$ROOT/scripts/espeak-gen/Cargo.toml" -- --out "$OUT"

echo "Done:"
ls -lh "$OUT"