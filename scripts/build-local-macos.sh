#!/usr/bin/env bash
# Build TinyDict from source ON the target Mac — no signing, no quarantine.
#
# Why this works without Developer ID: com.apple.quarantine is only put on
# files that arrive from the internet. A binary produced by the local
# compiler is not marked, so Gatekeeper lets it open even without a
# Developer ID signature. This is the free alternative to signing for
# anyone who is willing to build from source.
#
# Disk hygiene: the script tracks everything it installs itself and removes
# it after the build (rustup, added targets/toolchains, Tauri CLI, fetched
# models, $ROOT/target, new files in $ROOT/dist). Anything that already
# existed is left untouched. Before deleting anything it prints a summary
# of what will be removed and what will be kept, and asks for confirmation
# (y/N). Exceptions:
#   - Xcode Command Line Tools are a system-wide component, not per-user
#     junk: kept by default, removed only with CLT_REMOVE=1.
#   - CLEANUP=0 disables all cleanup; CONFIRM=0 deletes without asking
#     (useful for unattended re-runs — without a TTY cleanup is skipped).
#
# Usage (from a checkout / unpacked source tarball):
#   ./scripts/build-local-macos.sh
#   UNIVERSAL=1 ./scripts/build-local-macos.sh   # universal binary instead
#   OPEN_APP=0 ./scripts/build-local-macos.sh    # build only, do not launch
#   STOP_APP=0 ./scripts/build-local-macos.sh    # do not quit a running copy before replacing it
#   INSTALL_DIR=/Applications ./scripts/build-local-macos.sh
#
# Update flow: when a previous TinyDict is already installed (and running),
# the install step quits it first, swaps the .app, and relaunches it — so a
# rebuild is a drop-in replacement, no manual quit/reopen needed.
#
# The script installs what is missing (Xcode Command Line Tools, Rust,
# Tauri CLI) and fetches the models. First run takes a while; later runs
# reuse the Rust cache. Do not ship this as a single standalone script:
# it needs the source tree next to it — ship it with the sources (or a
# source tarball). Obfuscating the sources defeats the point: users build
# exactly what they can inspect.
set -euo pipefail

[ "$(uname -s)" = "Darwin" ] || { echo "This script is for macOS only (uname: $(uname -s))." >&2; exit 1; }

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[ -f "$ROOT/Cargo.toml" ] && [ -f "$ROOT/scripts/build-macos.sh" ] \
  || { echo "Run this from a TinyDict source checkout (script expects the repo root above it)." >&2; exit 1; }

UNIVERSAL="${UNIVERSAL:-0}"
OPEN_APP="${OPEN_APP:-1}"
STOP_APP="${STOP_APP:-1}"
INSTALL_DIR="${INSTALL_DIR:-$HOME/Applications}"
CLEANUP="${CLEANUP:-1}"
CONFIRM="${CONFIRM:-1}"
CLT_REMOVE="${CLT_REMOVE:-0}"

# ------------------------------------------------------------------ logging
log()  { printf '[%s] %s\n' "$(date '+%H:%M:%S')" "$*"; }
step() { printf '\n==> %s\n' "$*"; }
ok()   { printf '    OK: %s\n' "$*"; }
warn() { printf '    WARN: %s\n' "$*" >&2; }

# ------------------------------------------------------------------ tracking
# What the script itself installed/created — cleanup() removes exactly this
# and nothing else. Pre-existing tools, caches and files are never touched.
INSTALLED_RUSTUP=0
INSTALLED_TAURI_CLI=0
INSTALLED_TOOLCHAIN=0
ADDED_TARGETS=()
CLT_INSTALLED=0
FETCHED_MODELS=()          # model files that were missing before the fetch
REGISTRY_BEFORE=0
TARGET_BEFORE=0
ESPEAK_TARGET_BEFORE=0
DIST_BEFORE=""

snapshot_dist() {
  [ -d "$ROOT/dist" ] && find "$ROOT/dist" -type f -print | sort || true
}

# What cleanup would delete, one item per line (empty if nothing to do).
cleanup_plan() {
  if [ "$INSTALLED_RUSTUP" = "1" ]; then
    printf '%s\n' "$HOME/.cargo" "$HOME/.rustup"
  else
    if [ "$INSTALLED_TAURI_CLI" = "1" ]; then
      printf '%s\n' "$HOME/.cargo/bin/tauri" "$HOME/.cargo/bin/cargo-tauri"
      [ "$REGISTRY_BEFORE" = "0" ] && printf '%s\n' "$HOME/.cargo/registry"
    fi
    [ "$INSTALLED_TOOLCHAIN" = "1" ] && printf '%s\n' "rustup toolchain: stable"
    if [ "${#ADDED_TARGETS[@]}" -gt 0 ]; then
      local t
      for t in "${ADDED_TARGETS[@]}"; do
        printf '%s\n' "rustup target: $t"
      done
    fi
  fi
  if [ "${#FETCHED_MODELS[@]}" -gt 0 ]; then
    local f
    for f in "${FETCHED_MODELS[@]}"; do
      printf '%s\n' "$ROOT/models/$f"
    done
  fi
  [ "$ESPEAK_TARGET_BEFORE" = "0" ] && [ -d "$ROOT/scripts/espeak-gen/target" ] \
    && printf '%s\n' "$ROOT/scripts/espeak-gen/target"
  if [ -n "$DIST_BEFORE" ]; then
    local d
    while IFS= read -r d; do
      printf '%s\n' "$DIST_BEFORE" | grep -Fxq "$d" || printf '%s\n' "$d"
    done < <(find "$ROOT/dist" -type f -print 2>/dev/null || true)
  elif [ -d "$ROOT/dist" ]; then
    printf '%s\n' "$ROOT/dist"
  fi
  [ "$TARGET_BEFORE" = "0" ] && [ -d "$ROOT/target" ] && printf '%s\n' "$ROOT/target"
  if [ "$CLT_REMOVE" = "1" ] && [ "$CLT_INSTALLED" = "1" ]; then
    printf '%s\n' "/Library/Developer/CommandLineTools (Xcode CLT)"
  fi
}

# What cleanup deliberately leaves alone.
preserved_list() {
  [ "$INSTALLED_RUSTUP" = "0" ] && printf '%s\n' "Rust / rustup (pre-existing)"
  [ "$INSTALLED_TAURI_CLI" = "0" ] && printf '%s\n' "Tauri CLI (pre-existing)"
  [ "$INSTALLED_TOOLCHAIN" = "0" ] && printf '%s\n' "stable toolchain (pre-existing)"
  [ "${#ADDED_TARGETS[@]}" -eq 0 ] && printf '%s\n' "rustup targets (none added)"
  [ "$TARGET_BEFORE" = "1" ] && printf '%s\n' "$ROOT/target (pre-existing)"
  [ -n "$DIST_BEFORE" ] && printf '%s\n' "$ROOT/dist (pre-existing files)"
  printf '%s\n' "$INSTALL_DIR/TinyDict.app (the installed app)"
}

cleanup() {
  step "Cleanup summary"
  if [ "$CLEANUP" != "1" ]; then
    log "CLEANUP=0 — skipping cleanup entirely."
    return 0
  fi
  local plan
  plan="$(cleanup_plan)"
  if [ -z "$plan" ]; then
    ok "nothing to clean up — everything used was pre-existing."
    return 0
  fi
  log "Will be REMOVED (installed/created by this script):"
  printf '%s\n' "$plan" | sed 's/^/    - /'
  log "Will be KEPT (pre-existing or the installed app):"
  preserved_list | sed 's/^/    - /'
  if [ "$CONFIRM" = "1" ]; then
    if [ ! -t 0 ]; then
      warn "no TTY — skipping cleanup without confirmation (rerun with CONFIRM=0 to clean automatically)."
      return 0
    fi
    local ans
    printf 'Proceed with cleanup? [y/N] '
    read -r ans || ans=""
    case "$ans" in
      y|Y|yes|YES) log "confirmed — cleaning up." ;;
      *) log "aborted by user — nothing was removed."; return 0 ;;
    esac
  else
    log "CONFIRM=0 — cleaning up without asking."
  fi
  local item
  while IFS= read -r item; do
    case "$item" in
      rustup\ toolchain:*) rustup toolchain remove stable 2>/dev/null || true ;;
      rustup\ target:*)    rustup target remove "${item##*: }" 2>/dev/null || true ;;
      *CommandLineTools*)  sudo rm -rf /Library/Developer/CommandLineTools; sudo xcode-select -d 2>/dev/null || true ;;
      *)                   rm -rf "$item" ;;
    esac
  done <<< "$plan"
  ok "cleanup done."
}

# ------------------------------------------------------------------ helpers
have_clang() { command -v xcode-select >/dev/null 2>&1 && xcode-select -p >/dev/null 2>&1 && xcrun --find clang >/dev/null 2>&1; }

ensure_xcode_clt() {
  step "Checking Xcode Command Line Tools"
  if have_clang; then ok "found: $(xcode-select -p)"; return 0; fi
  log "not found — installing (sudo password required)."
  log "Accept the installer dialog; waiting until clang is available."
  sudo xcode-select --install || true
  CLT_INSTALLED=1
  local i
  for i in $(seq 1 40); do
    if have_clang; then ok "Xcode CLT ready: $(xcode-select -p)"; return 0; fi
    log "waiting for CLT install ($i/40, 30s interval)..."
    sleep 30
  done
  echo "Xcode CLT still not ready after 20 minutes — finish the install and re-run this script." >&2
  exit 1
}

rust_version_ok() { # >= 1.85
  local v major minor
  v="$(rustc --version 2>/dev/null | awk '{print $2}')"
  major="${v%%.*}"; minor="$(printf '%s' "$v" | cut -d. -f2)"
  [ -n "${major:-}" ] && [ -n "${minor:-}" ] && { [ "$major" -gt 1 ] || { [ "$major" -eq 1 ] && [ "$minor" -ge 85 ]; }; }
}

# Put $HOME/.cargo/bin at the front of PATH and drop the shell's
# command hash cache. The rustup installer only edits ~/.zshrc /
# ~/.bash_profile for future shells — the current shell still has the
# old PATH, so every `cargo`/`rustup` call below must see the new
# install through this explicit export, not through the rc files.
add_cargo_to_path() {
  case ":$PATH:" in
    *":$HOME/.cargo/bin:"*) : ;;  # already present
    *) export PATH="$HOME/.cargo/bin:$PATH" ;;
  esac
  hash -r 2>/dev/null || true
}

ensure_rust() {
  step "Checking Rust"
  # Pre-existing rustup install that is just missing from PATH: recover it
  # instead of installing over it (cleanup must never delete it).
  if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    log "cargo found in $HOME/.cargo/bin but not in PATH — recovering PATH."
    add_cargo_to_path
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    if [ -d "$HOME/.rustup" ] || [ -x "$HOME/.cargo/bin/rustup" ]; then
      log "cargo not in PATH, but a rustup install exists under $HOME — using it."
      add_cargo_to_path
    else
      log "cargo not found — installing Rust via rustup (official installer)."
      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
      # The installer updates ~/.zshrc/~/.bash_profile for future shells
      # only; the current shell's PATH is still the old one. Add the new
      # install explicitly — otherwise the `rustup`/`rustc` calls below
      # fail with "command not found" right after a successful install.
      add_cargo_to_path
      command -v cargo >/dev/null 2>&1 || { echo "rustup install finished but cargo is still not on PATH ($HOME/.cargo/bin missing?)" >&2; exit 1; }
      INSTALLED_RUSTUP=1
      ok "rustup installed (will be removed by cleanup)."
    fi
  else
    ok "cargo found: $(command -v cargo) ($(rustc --version 2>/dev/null || echo 'rustc unknown'))"
  fi
  if ! command -v rustup >/dev/null 2>&1; then
    log "rustup not on PATH — adding $HOME/.cargo/bin and retrying."
    add_cargo_to_path
    command -v rustup >/dev/null 2>&1 || { echo "rustup not found on PATH; install Rust via rustup first." >&2; exit 1; }
  fi
  if ! rust_version_ok; then
    if ! rustup toolchain list 2>/dev/null | grep -q '^stable'; then
      INSTALLED_TOOLCHAIN=1
    fi
    log "stable toolchain missing or older than 1.85 — installing stable."
    rustup toolchain install stable --profile minimal
    rustup default stable
    ok "stable toolchain ready: $(rustc --version)"
  else
    ok "rustc >= 1.85: $(rustc --version)"
  fi
  local host
  host="$(rustc -vV | awk '/^host:/ {print $2}')"
  case "$host" in
    aarch64-apple-darwin|x86_64-apple-darwin) log "host triple: $host" ;;
    *) echo "Unsupported host triple: $host" >&2; exit 1 ;;
  esac
  local targets
  if [ "$UNIVERSAL" = "1" ]; then targets="x86_64-apple-darwin aarch64-apple-darwin"; else targets="$host"; fi
  local t
  for t in $targets; do
    if rustup target list --installed 2>/dev/null | grep -q "$t"; then
      ok "target already installed: $t"
      continue
    fi
    log "adding target: $t"
    ADDED_TARGETS+=("$t")
    rustup target add "$t"
    ok "target added: $t (will be removed by cleanup)"
  done
}

ensure_tauri_cli() {
  step "Checking Tauri CLI"
  if cargo tauri --version >/dev/null 2>&1; then
    ok "found: $(cargo tauri --version)"
    return 0
  fi
  [ -d "$HOME/.cargo/registry" ] && REGISTRY_BEFORE=1
  log "not found — installing Tauri CLI (cargo install tauri-cli, one-time)."
  cargo install tauri-cli --version '^2' --locked
  INSTALLED_TAURI_CLI=1
  ok "Tauri CLI installed (will be removed by cleanup)."
}

# ------------------------------------------------------------------ setup
log "TinyDict local build — UNIVERSAL=$UNIVERSAL, INSTALL_DIR=$INSTALL_DIR, OPEN_APP=$OPEN_APP, STOP_APP=$STOP_APP, CLEANUP=$CLEANUP, CONFIRM=$CONFIRM"
ensure_xcode_clt
ensure_rust
ensure_tauri_cli

# Models: only fetch what is missing (tauri.conf.json embeds them in the .app).
step "Checking models"
MODEL_FILES=(en-ru-uk.tzf.gz silero_vad.onnx.gz tinylid.bin.gz tinypar.tpar.gz espeak-data.tgz)
missing_models() {
  local f
  for f in "${MODEL_FILES[@]}"; do
    [ -f "$ROOT/models/$f" ] || return 0
  done
  return 1
}
if missing_models; then
  for f in "${MODEL_FILES[@]}"; do
    if [ -f "$ROOT/models/$f" ]; then ok "present: models/$f"; else FETCHED_MODELS+=("$f"); fi
  done
  log "missing: ${FETCHED_MODELS[*]} — fetching (~39 MB)."
  bash "$ROOT/scripts/fetch-models.sh"
  if [ ! -f "$ROOT/models/espeak-data.tgz" ]; then
    [ -d "$ROOT/scripts/espeak-gen/target" ] && ESPEAK_TARGET_BEFORE=1
    log "generating models/espeak-data.tgz"
    bash "$ROOT/scripts/fetch-espeak-data.sh"
  fi
  ok "models ready (fetched files will be removed by cleanup)."
else
  ok "all models already present — nothing fetched."
fi

# Snapshot the pre-existing state the build will pollute, before building.
[ -d "$ROOT/target" ] && TARGET_BEFORE=1
DIST_BEFORE="$(snapshot_dist)"
log "pre-existing state recorded (target/: ${TARGET_BEFORE}, dist/ files: $(printf '%s' "$DIST_BEFORE" | grep -c . || true))."

# ------------------------------------------------------------------ build
step "Building TinyDict (UNIVERSAL=$UNIVERSAL)"
if [ "$UNIVERSAL" = "1" ]; then
  UNIVERSAL=1 bash "$ROOT/scripts/build-macos.sh"
else
  # Native Mac: build only the host arch. (build-macos.sh with
  # UNIVERSAL=0 would otherwise build both arches and discard one.)
  HOST="$(rustc -vV | awk '/^host:/ {print $2}')"
  UNIVERSAL=0 TARGET="$HOST" bash "$ROOT/scripts/build-macos.sh"
fi
ok "build finished."

APP=""
if [ "$UNIVERSAL" = "1" ]; then
  APP="$ROOT/target/universal-apple-darwin/release/bundle/macos/TinyDict.app"
else
  HOST="$(rustc -vV | awk '/^host:/ {print $2}')"
  APP="$ROOT/target/$HOST/release/bundle/macos/TinyDict.app"
fi
[ -d "$APP" ] || { echo "Build finished but no .app at $APP" >&2; exit 1; }
log "found: $APP"

# Sign with a STABLE local identity, not ad-hoc. macOS TCC binds
# Accessibility / Input Monitoring / Microphone grants to the code
# signature (cdhash): an ad-hoc signature changes on every rebuild, so
# every rebuild silently drops the grants the user gave — the toggle in
# System Settings looks enabled, but CGPreflightListenEventAccess()
# returns false for the new binary and the key trigger only works while
# TinyDict is frontmost. A self-signed certificate (CN below) gives the
# same signature on every rebuild, so grants persist.
#   TINYDICT_SIGN_IDENTITY="Some Identity"  — use an existing identity.
#   otherwise: reuse / generate "TinyDict Local Signing" in the login
#   keychain; fall back to ad-hoc if that fails (build still works).
SIGN_IDENTITY="${TINYDICT_SIGN_IDENTITY:-}"
if [ -z "$SIGN_IDENTITY" ] && security find-identity -p codesigning 2>/dev/null | grep -q '"TinyDict Local Signing"'; then
  SIGN_IDENTITY="TinyDict Local Signing"
fi
if [ -z "$SIGN_IDENTITY" ] && command -v openssl >/dev/null 2>&1; then
  log "creating local signing identity 'TinyDict Local Signing' (one-time)"
  _sign_tmp="$(mktemp -d)" || _sign_tmp=""
  if [ -n "$_sign_tmp" ] && (
    cd "$_sign_tmp" || exit 1
    openssl req -x509 -newkey rsa:2048 -days 3650 -nodes \
      -keyout dev.key -out dev.crt \
      -subj "/CN=TinyDict Local Signing" \
      -addext "keyUsage=critical,digitalSignature" \
      -addext "extendedKeyUsage=codeSigning" >/dev/null 2>&1 &&
    openssl pkcs12 -export -legacy -in dev.crt -inkey dev.key \
      -out dev.p12 -password pass:tinydict >/dev/null 2>&1 &&
    security import dev.p12 -k "$HOME/Library/Keychains/login.keychain-db" \
      -P tinydict -T /usr/bin/codesign >/dev/null 2>&1
  ); then
    SIGN_IDENTITY="TinyDict Local Signing"
    ok "local signing identity created"
  else
    log "signing identity setup failed — falling back to ad-hoc"
  fi
  [ -n "$_sign_tmp" ] && rm -rf "$_sign_tmp"
fi
if [ -n "$SIGN_IDENTITY" ]; then
  log "signing $APP with identity: $SIGN_IDENTITY"
  # Signing/verification must not abort the install: a failed verify (e.g.
  # self-signed cert not trusted by codesign --strict) is a warning, the
  # copy below is what the user actually wants. `set -e` + `&&` chains
  # would otherwise exit here and nothing gets copied.
  if codesign --force --deep --sign "$SIGN_IDENTITY" "$APP"; then
    if codesign --verify --deep --strict "$APP"; then
      ok "codesign ($SIGN_IDENTITY): OK"
    else
      warn "codesign --verify failed for $SIGN_IDENTITY — installing anyway"
    fi
    codesign -dv --verbose=4 "$APP" 2>&1 | grep -E "Authority|Signature" | head -2 || true
  else
    warn "codesign with $SIGN_IDENTITY failed — falling back to ad-hoc"
    codesign --force --deep --sign - "$APP" || true
  fi
else
  log "ad-hoc signing $APP (grants will reset on rebuild — set up a signing identity)"
  codesign --force --deep --sign - "$APP" || warn "ad-hoc codesign failed — installing unsigned"
  codesign --verify --deep --strict "$APP" 2>/dev/null && ok "codesign (ad-hoc): OK" \
    || warn "codesign --verify failed (ad-hoc) — installing anyway"
fi

# Quit a running installed copy before swapping the bundle. Graceful first
# (Apple event by bundle id, so only TinyDict is targeted), then TERM, then
# KILL. No-op when nothing is running. Process name is the binary name
# (`tinydict`, from src-tauri/Cargo.toml); bundle id is from tauri.conf.json.
stop_installed_app() {
  pgrep -x tinydict >/dev/null 2>&1 || return 0
  log "stopping running TinyDict (update: replacing installed copy)"
  osascript -e 'quit app id "dev.tinydict.desktop"' >/dev/null 2>&1 || true
  local i
  for i in $(seq 1 25); do pgrep -x tinydict >/dev/null 2>&1 || return 0; sleep 0.2; done
  pkill -x tinydict 2>/dev/null || true
  for i in $(seq 1 10); do pgrep -x tinydict >/dev/null 2>&1 || return 0; sleep 0.2; done
  pkill -9 -x tinydict 2>/dev/null || true
  for i in $(seq 1 10); do pgrep -x tinydict >/dev/null 2>&1 || break; sleep 0.2; done
  pgrep -x tinydict >/dev/null 2>&1 && warn "TinyDict still running after SIGKILL — replacing anyway" || true
}

# ------------------------------------------------------------------ install
step "Installing"
mkdir -p "$INSTALL_DIR"
# Stage the new bundle next to the destination first: if the copy fails, the
# old (possibly running) install is untouched. Only once the new bundle is
# fully in place do we stop the old copy and swap.
STAGED="$INSTALL_DIR/.TinyDict.app.tmp.$$"
rm -rf "$STAGED"
log "copying $APP -> $STAGED"
cp -R "$APP" "$STAGED"
[ -d "$STAGED" ] || {
  echo "Copy failed: $STAGED does not exist after cp -R (source: $APP)" >&2
  exit 1
}
if [ "$STOP_APP" = "1" ]; then
  stop_installed_app
fi
log "replacing $INSTALL_DIR/TinyDict.app"
rm -rf "$INSTALL_DIR/TinyDict.app"
mv "$STAGED" "$INSTALL_DIR/TinyDict.app"
[ -d "$INSTALL_DIR/TinyDict.app" ] || {
  echo "Install failed: $INSTALL_DIR/TinyDict.app missing after swap (staged: $STAGED)" >&2
  exit 1
}
ok "installed: $INSTALL_DIR/TinyDict.app"

if [ "$OPEN_APP" = "1" ]; then
  log "launching $INSTALL_DIR/TinyDict.app"
  open "$INSTALL_DIR/TinyDict.app" || true
fi
log "Done. Grant microphone / Accessibility permission on first launch if prompted."

cleanup
