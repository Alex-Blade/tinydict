#!/usr/bin/env bash
# Downloads TinyASR models (en-ru-uk + silero VAD + tinylid + tinypar, ~38 MB gz)
# from HuggingFace TelegramMessenger/TinyASR into ./models.
# The models are licensed under Apache-2.0 (see models/LICENSE after downloading).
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

for f in "${FILES[@]}"; do
  name="$(basename "$f")"
  echo "==> ${name}"
  curl -sSL --fail -o "${OUT}/${name}.tmp" "${BASE}/${f}"
  mv "${OUT}/${name}.tmp" "${OUT}/${name}"
done

echo "Done:"
ls -lh "$OUT"
