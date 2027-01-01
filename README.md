# TinyDict

Lightweight voice input for Windows and macOS: hotkey trigger → microphone recording →
offline speech recognition ([tinyasr](https://huggingface.co/TelegramMessenger/TinyASR)
model, en/ru/uk) → text injection into the active field. Audio never leaves your computer.

Full plan — in [`tinydict-plan.md`](tinydict-plan.md).

## Your tray STT

TinyDict lives in the tray — the icon shows what it is doing right now:

![TinyDict tray icon switching between Ready, Listening, Recording and Processing](docs/screenshots/tray-statuses.gif)

## Features

- **Trigger**: double press of a rare key (Right Ctrl / Right Cmd by default),
  hold-to-talk mode, customizable key combination. All hook events
  pass through — nothing is suppressed.
- **Wake word (voice activation)**: on-demand mode (tray → "Listen by voice"):
  the app listens continuously for a configurable activation phrase (any
  script — en/ru/uk recognition + espeak-ng phonetic matching across
  languages/scripts), then starts recording. Optional stop-by-voice during
  recording. Same tinyasr models, no extra recognition engine. The listening
  session is pinned to the phrase's language (by script: Latin → en,
  Cyrillic → ru/uk; override via `wakeWord.lang`) — single short utterances
  in a multi-language session are unreliable, and one language per re-decode
  is cheaper.
- **Languages**: en / ru / uk + auto-detection (tinylid); ru on uncertainty.
- **Recording**: cpal, native device rate → custom windowed-sinc resampler → 16 kHz mono;
  duration limit 10–600 s (default 120).
- **Text injection**: character-by-character typing (enigo) or clipboard + Ctrl/Cmd+V (with clipboard
  save/restore).
- **Tray indicator**: four icons (idle / listening / recording / processing) + dynamic tooltip;
  menu: language, trigger mode, listen by voice, settings, autostart, quit.
- **Models** (~38 MB gzip + ~5 MB espeak data) are embedded in the installer and unpacked into
  the app-data dir on first run with integrity check (gzip CRC).
- Settings — JSON in the config-dir, hot reload; settings window built on Tauri (vanilla JS).

## Structure

```
crates/tinydict-core      # all logic: config, trigger (win/mac hooks), audio, resample,
                          # bundle (gz→app-data), asr (tinyasr+lid), inject, wakeword, engine
crates/tinydict-harness   # CLI for development/smoke tests
scripts/espeak-gen        # generator for the espeak-ng data subset (models/espeak-data.tgz)
src-tauri                 # Tauri shell: tray + menu + settings window
ui/                       # settings frontend (vanilla JS, no bundler)
models/                   # gz models + espeak data (gitignored; see scripts/fetch-*.sh)
```

## Building

Requirements: Rust ≥ 1.85 (edition 2024), one-time internet access for the models.

```sh
bash scripts/fetch-models.sh          # download models into ./models
bash scripts/fetch-espeak-data.sh     # build the espeak-ng data subset (wake-word phonetics)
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

**macOS without signing:** on a Mac, [`scripts/build-local-macos.sh`](scripts/build-local-macos.sh)
installs the toolchain (Xcode CLT, Rust, Tauri CLI), fetches the models and
builds the `.app` locally. A locally compiled binary gets no
`com.apple.quarantine`, so it opens without Developer ID signing — the free
alternative to the $99/year Apple Developer Program for users who build from
source. It needs the source tree next to it; ship it with the sources.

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
cargo run -p tinydict-harness -- engine --models models        # full engine, stdin: <Enter>=toggle, l=listen, q=quit
cargo run -p tinydict-harness -- wakeword --phrase "hey dict" --tts "hey dict"   # wake-word bench
cargo run -p tinydict-harness -- wakeword-live --phrase "hey dict"               # real listener on the mic
```

`transcribe` prints the lid result and the text; `TINYDEBUG_LID=1` adds VAD diagnostics.

`wakeword` is the wake-word pipeline bench: it builds a timeline from
espeak-ng-synthesized phrases (`--tts`, `--tts-ru`) and/or WAV files
(`--file`), feeds it through a live tinyasr `Session` in 250 ms chunks (like
the real listener), runs the phrase matcher, and prints detection hits,
latency, CPU time and RTF. `wakeword-live` runs the real `Listener` on the
real microphone (prints when the phrase is detected).

## Wyoming STT server (Home Assistant)

Passive speech-to-text service: no microphone, no dictation engine. Build
the standalone binary (or use the harness subcommand for development):

```sh
cargo build --release -p tinydict-server
./target/release/tinydict-server --models models --zeroconf   # :10300

cargo run -p tinydict-harness -- wyoming --models models --port 10300
```

With `--zeroconf` the server announces `_wyoming._tcp.local.` via mDNS.
In Home Assistant: Settings → Devices & services → Add Integration →
**Wyoming Protocol** (host:port, or discovered via mDNS), then Voice
assistants → Add assistant (STT = TinyDict, wake word = openWakeWord on
the satellite, TTS = Piper). A `key = value` config file is supported:
`--config FILE` (CLI flags override it); see
`deploy/tinydict-server.conf.example`.

Packaging: `deploy/tinydict-server.service` (systemd) and
`docker/Dockerfile` (needs `--network host` for mDNS). Wyoming has no
authentication by design — LAN only.

For non-HA clients, `--http` serves an OpenAI-compatible HTTP API on
`:8080`: `GET /health`, `GET /v1/models`, and
`POST /v1/audio/transcriptions` (multipart `file` = WAV or raw PCM16,
optional `language` = `en`/`ru`/`uk`/`auto`; or a raw body with
`?rate=`/`?language=`). Set `--http-token` (or `TINYDICT_HTTP_TOKEN`)
for anything beyond loopback; requests are rate-limited per IP.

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
  "autostart": false,
  "wakeWord": {
    "phrase": "hey dict",
    "stopPhrase": "",
    "stopByVoice": false,
    "phonetic": true,
    "lang": ""
  },
  "deleteWords": {
    "enabled": false,
    "template": "delete {n} words",
    "maxWords": 20,
    "keyCombo": "",
    "fallbackCombo": null
  }
}
```

`deleteWords`: voice command “delete m words” (e.g. `template: "удали {n} слов"`).
Say it while listening and the last `m` words are deleted from the focused
field without starting a recording; in hotkey mode the whole transcript must
be the command. The count is a number word (en/ru/uk, 1–20) or digits, capped
by `maxWords`. Empty `keyCombo` → platform default: `Alt+Backspace` on macOS,
`Ctrl+Backspace` on Windows/Linux; `fallbackCombo` is tried only if sending
the primary combo fails. Off by default — deletion is destructive.

`wakeWord.lang`: empty → the listening session's language is estimated from
the phrase's script (Latin → en, Cyrillic → ru+uk, mixed → all model
languages); set it explicitly (e.g. `"en"`) to pin the session to one
language — useful when the phrase is written in one script but spoken in
another (the phonetic layer then matches across scripts). Pinning one
language also halves the re-decode cost (a multi-language session runs one
full-context pass per language).

### Wake-word mode: measured behaviour (real speech, 4-core VM)

Validated with YouTube audio + ground-truth captions (TED-Ed "Glue or tape?"
with author captions; Shukshin "Охота жить", professional reading):

- Recognition on human speech is near-verbatim (en and ru); single-word and
  multi-word phrases both detect; unrelated speech produces no triggers.
- CPU: ~0.07 cpu-s per audio-s of silence (idle); 0.24–0.38 during English
  speech (en-pinned session); up to ~0.55 during continuous Russian speech
  (ru+uk session — pin `lang: "ru"` to halve it).
- **Latency**: words commit at turn end — after a pause (end-of-turn head at
  0.24–0.48 s of silence) or after 3 s of silence. Say the wake phrase and
  **pause briefly afterwards** for fast detection; mid-sentence without a
  pause, detection waits for the turn to end (measured: up to ~13 s on
  continuous narration with no pauses).
- Prefer 2+ word phrases: fewer false triggers, and a commit batch may
  contain several sentences (the matcher checks every word, mid-batch
  included).

Key names are Windows VK names (`RControl`, `RShift`, `RWin`, …) on Windows and
macOS keycode names (`RCommand`, `RShift`, …) on macOS; the tables are in `config.rs`.
Reserved system combinations (Alt+Space, Cmd+Space, Cmd+Shift+Space) are rejected.

On macOS, double-tap / hold need **Accessibility** (or Input Monitoring) in
System Settings → Privacy & Security — `CGEventTapCreate` returns NULL without
it. The app retries every 2 s and picks the grant up without a restart; combo
mode (Carbon) needs no permission. Double-tapping Fn/Globe, Command or
Control is a built-in macOS Dictation shortcut, and a listen-only tap
cannot suppress it. So on macOS the default trigger is **Hold** on
RCommand (a single press never triggers Dictation), and double-tap on
Fn/Command/Control is rejected in `trigger_spec` — the engine falls back
to Hold and reports the conflict. (The orange microphone pill in the menu
bar is just macOS's "an app is using the microphone" indicator — it
appears for TinyDict itself, not only for system Dictation.)

The tray icon itself can silently vanish on macOS (Tauri bug #12060,
frequent `set_icon`/`set_menu` calls destroy the `NSStatusItem`): the
shell only touches the native tray when the engine state actually
changes, uses coloured (non-template) icons, and recreates the tray on
`Reopen` or on a failed update.

## Settings

The settings window (Tauri + vanilla JS, no bundler) edits the same JSON
config shown above, with hot reload — no restart needed. It follows the
system light/dark theme:

<table>
  <tr>
    <td><img src="docs/screenshots/settings-light.png" alt="TinyDict settings window (light theme)" width="270"></td>
    <td><img src="docs/screenshots/settings-dark.png" alt="TinyDict settings window (dark theme, recording)" width="270"></td>
  </tr>
</table>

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
- espeak-ng data subset (wake-word phonetics): GPL-3.0-or-later, © eSpeak NG contributors
  (the data is extracted from the pure-Rust [espeak-ng crate](https://crates.io/crates/espeak-ng)).

## AI assistance

This project was developed with the assistance of AI language models:

- [Qwen4-35B-A3B](https://huggingface.co/Qwen/Qwen4-35B-A3B) (Alibaba Qwen Team) — Apache-2.0
- [Muse Glimmer 1.5](https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B) (Meta Superintelligence Labs) — Apache-2.0

They were used during development (code, debugging, documentation). Neither model is
bundled with TinyDict or used at runtime: speech recognition runs entirely on the
local tinyasr models listed above. No model weights are redistributed in this repository.