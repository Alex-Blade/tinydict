# TinyDict

Lightweight voice input for Windows and macOS: hotkey trigger → microphone recording →
offline speech recognition ([tinyasr](https://huggingface.co/TelegramMessenger/TinyASR)
model, en/ru/uk) → text injection into the active field. Audio never leaves your computer.

Full plan — in [`tinydict-plan.md`](tinydict-plan.md).

## Features

- **Trigger**: double press of a rare key (Right Ctrl / Right Cmd by default),
  hold-to-talk mode, customizable key combination. All hook events
  pass through — nothing is suppressed.
- **Languages**: en / ru / uk + auto-detection (tinylid); ru on uncertainty.
- **Recording**: cpal, native device rate → custom windowed-sinc resampler → 16 kHz mono;
  duration limit 10–600 s (default 120).
- **Text injection**: character-by-character typing (enigo) or clipboard + Ctrl/Cmd+V (with clipboard
  save/restore).
- **Tray indicator**: three icons (idle / recording / processing) + dynamic tooltip;
  menu: language, trigger mode, settings, autostart, quit.
- **Models** (~38 MB gzip) are embedded in the installer and unpacked into the app-data dir
  on first run with integrity check (gzip CRC).
- Settings — JSON in the config-dir, hot reload; settings window built on Tauri (vanilla JS).

## Structure

```
crates/tinydict-core      # all logic: config, trigger (win/mac hooks), audio, resample,
                          # bundle (gz→app-data), asr (tinyasr+lid), inject, engine
crates/tinydict-harness   # CLI for development/smoke tests
src-tauri                 # Tauri shell: tray + menu + settings window
ui/                       # settings frontend (vanilla JS, no bundler)
models/                   # gz models (gitignored; see scripts/fetch-models.sh)
```

## Building

Requirements: Rust ≥ 1.85 (edition 2024), one-time internet access for the models.

```sh
bash scripts/fetch-models.sh          # download models into ./models
cargo test --workspace                # core unit tests
cargo run -p tinydict                 # tauri dev (settings window + tray)
```

**Cross-building for all platforms (Windows/macOS from a Linux host) is fully
described in [`CROSS-BUILD.md`](CROSS-BUILD.md):** toolchains, commands, pitfalls
(including why the `windows-gnu` cross-build from Debian segfaults and what to
use instead) and built-in diagnostics. In brief: Windows — `cargo-xwin`
(MSVC target), macOS — `zig cc` + `scripts/make-appbundle.sh`, Linux — native.

**Building on native hosts + signing/notarization:**
[`scripts/build-windows.ps1`](scripts/build-windows.ps1) and
[`scripts/build-macos.sh`](scripts/build-macos.sh); what is needed for signing —
in [`SIGNING.md`](SIGNING.md).

Linux dependencies for Tauri (Debian/Ubuntu):

```sh
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libxdo-dev libasound2-dev libssl-dev
```

Installers (nsis/msi, dmg, deb/appimage):

```sh
cargo install tauri-cli --version "^2"
cd src-tauri && cargo tauri build
```

## Harness (CLI)

```sh
cargo run -p tinydict-harness -- list-mics
cargo run -p tinydict-harness -- record 5 --out rec.wav        # record from the microphone
cargo run -p tinydict-harness -- transcribe --file rec.wav --models models
cargo run -p tinydict-harness -- type "hello"                  # text injection
cargo run -p tinydict-harness -- engine --models models        # full engine, stdin: <Enter>=toggle, q=quit
```

`transcribe` prints the lid result and the text; `TINYDEBUG_LID=1` adds VAD diagnostics.

## Configuration

`~/.config/dev.tinydict.desktop/config.json` (Linux), `%APPDATA%\dev.tinydict.desktop\config.json`
(Windows), `~/Library/Application Support/dev.tinydict.desktop/config.json` (macOS):

```json
{
  "trigger": { "mode": "doubletap", "doubleTapKey": "RControl", "combo": "Ctrl+Alt+Space", "holdKey": "RControl" },
  "maxRecordSec": 120,
  "language": "auto",
  "injection": "type",
  "micDevice": "default",
  "autostart": false
}
```

Key names are Windows VK names (`RControl`, `RShift`, `RWin`, …) on Windows and
macOS keycode names (`RCommand`, `RShift`, …) on macOS; the tables are in `config.rs`.
Reserved system combinations (Alt+Space, Cmd+Space, Cmd+Shift+Space) are rejected.

## Cross-checking from Linux

Full instructions (including the recommended MSVC path for Windows and the
`clang-cl` shim for xwin) — in [`CROSS-BUILD.md`](CROSS-BUILD.md).
In brief:

- Windows: `llvm-rc` is required (tauri-winres): `apt-get install llvm-14` + symlink in PATH.
- macOS: Objective-C compilation (objc2) via `zig cc` — the wrapper converts
  clang flags to zig targets (`x86_64/aarch64-macos-none`):

```sh
export CC_x86_64_apple_darwin=/path/to/zigcc.sh
export CC_aarch64_apple_darwin=/path/to/zigcc.sh
cargo check --workspace --target x86_64-apple-darwin
```

Real installer builds — in CI (`.github/workflows/ci.yml`: matrix ubuntu/windows/macos).

## Licenses

- Code: [GPL-3.0-or-later](LICENSE).
- tinyasr en-ru-uk models: Apache-2.0, © Telegram Messenger LLC / Dmytro Karaush
  (attribution — in the settings window, "About" section/footer).
- YODAS v3 dataset: CC BY 3.0.