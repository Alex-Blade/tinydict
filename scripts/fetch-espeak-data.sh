#!/usr/bin/env bash
# Builds models/espeak-data.tgz — the espeak-ng data subset (~5 MiB gz) for
# the wake-word phonetic matching layer (en/ru/uk).
#
# The data comes from the espeak-ng Rust crate's own bundled copy (exact
# layout the crate expects), via scripts/espeak-gen. GPL-compatible: espeak-ng
# is GPL-3.0-or-later (same license as TinyDict).
#
# The generated archive is identical whether espeak-gen is built in debug or
# release mode (it only extracts and repacks bundled data), so this uses a
# debug build: much faster to compile in CI. Re-runs skip regeneration when
# the archive already exists; pass --force to rebuild it.
set -euo pipefail

ROOT="$(dirname "$0")/.."
OUT="$ROOT/models/espeak-data.tgz"

if [ "${1:-}" != "--force" ] && [ -s "$OUT" ]; then
  echo "==> espeak-data.tgz already present, skipping (--force to rebuild)"
  ls -lh "$OUT"
  exit 0
fi

cargo run --manifest-path "$ROOT/scripts/espeak-gen/Cargo.toml" -- --out "$OUT"

echo "Done:"
ls -lh "$OUT"
