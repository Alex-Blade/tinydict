#!/usr/bin/env bash
# Downloads TinyASR models (en-ru-uk + silero VAD + tinylid + tinypar, ~38 MB gz)
# from HuggingFace TelegramMessenger/TinyASR into ./models.
# The models are licensed under Apache-2.0 (see models/LICENSE after downloading).
# Files that already exist and are non-empty are skipped (CI caches ./models),
# and downloads run in parallel.
set -euo pipefail

REPO="TelegramMessenger/TinyASR"
BASE="https://huggingface.co/${REPO}/resolve/main"
OUT="$(dirname "$0")/../models"
mkdir -p "$OUT"

FILES=(
  "models/en-ru-uk.tzf.gz"
  "models/silero_vad.onnx.gz"
  "models/tinylid.bin.gz"
  "models/tinypar.tpar.gz"
  "LICENSE"
)

fetch_one() {
  local f="$1"
  local name
  name="$(basename "$f")"
  if [ -s "${OUT}/${name}" ]; then
    echo "==> ${name} (cached)"
    return 0
  fi
  echo "==> ${name}"
  curl -sSL --fail -o "${OUT}/${name}.tmp" "${BASE}/${f}"
  mv "${OUT}/${name}.tmp" "${OUT}/${name}"
}

pids=()
for f in "${FILES[@]}"; do
  fetch_one "$f" &
  pids+=($!)
done
failed=0
for pid in "${pids[@]}"; do
  wait "$pid" || failed=1
done
[ "$failed" -eq 0 ] || { echo "download failed" >&2; exit 1; }

echo "Done:"
ls -lh "$OUT"
