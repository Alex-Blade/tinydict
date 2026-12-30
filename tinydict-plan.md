# TinyDict plan (v3)

Status: historical plan. Current behaviour: `README.md`, `CROSS-BUILD.md`, `SIGNING.md`.

Superseded by implementation (verified in code):

- Resampler: own windowed-sinc (`crates/tinydict-core/src/resample.rs`), not `rubato`.
- Tray icons: 4 states — idle / listening / recording / processing.
- macOS default trigger: Hold on RCommand. Double-tap on Fn/Command/Control rejected in `trigger_spec` (system Dictation shortcut).
- Wake-word session language pinned by phrase script; `wakeWord.lang` overrides (§3, M7).

## Decisions

| Item | Decision |
|---|---|
| Stack | Tauri v2 (Rust backend, minimal frontend for settings window) |
| Default trigger | Double press of rare key: Right Ctrl (Windows) / Right Cmd (macOS). Configurable |
| Custom combination | Any classic combination (`RegisterHotKey` / `RegisterEventHotKey`) + recorder in settings |
| Modes | Toggle (v1) + hold-to-talk (v1.1) on shared hook infrastructure |
| Max recording length | 120 s default, configurable 10–600 s |
| Languages | en-ru-uk package + tinylid (auto-detection) |
| Models | Bundled in installer (~38 MB gz), unpacked on first run |
| Text injection | Synthesized keystrokes (enigo); fallback: clipboard |
| Start/stop sound | None. Tray icon: idle / recording / processing + tooltip |
| License | TinyDict: GPL-3.0-or-later. `tinyasr` from crates.io (same license). Apache-2.0 models bundled with LICENSE |

## Environment facts

- `tinyasr` v0.1.0 on crates.io (published 16.12.2026): GPL-3.0-or-later (tarball contains full GPL text). Current GitHub main and HF card: Apache-2.0 (relicensed after publishing). Decision: `tinyasr = "0.1.0"` from crates.io; TinyDict under GPL-3.0-or-later.
- Edition 2024 → Rust ≥ 1.85 in toolchain and CI. Crate has zero dependencies.
- API (`include/tinyasr.h`): input mono float 16 kHz [-1, 1]; one language per recognition; streaming (`tinyasr_session_*`, commit/partial/replace/eou events) and file (`tinyasr_file_new/push/finish/next`, RAM ~2–3 MiB); `tinyasr_load_file(asr, vad)` expects unpacked `.tzf`; `tinyasr_set_threads(m, n)`; `tinyasr_set_para_file` (tinypar).
- tinylid: same library. `tinylid_detect(lid, pcm, n, "en,ru,uk", lang, len, &p)`.
- Model files (HF TelegramMessenger/TinyASR, `models/`):
  - `en-ru-uk.tzf.gz` — 33.4 MB; `silero_vad.onnx.gz` — 1.9 MB; `tinylid.bin.gz` — 3.9 MB; `tinypar.tpar.gz` — 0.7 MB. Total ~38 MB.
  - Apache-2.0 (repo LICENSE + HF). Bundled with LICENSE + attribution in About (Telegram Messenger / Dmytro Karaush; YODAS v3 dataset, CC BY 3.0).

## Architecture

```
[trigger: LL-hook/CGEventTap → double-tap | hold | custom combo]
        │ start/stop
[cpal: microphone capture → resample 16k mono f32 → buffer, guard ≤ maxRecordSec]
        │ on stop
[tinyasr: tinylid_detect → lang; file session → JSON events → text]
        │
[injection: enigo text() → fallback clipboard + Ctrl/Cmd+V]
        │
[tray: idle/recording/processing icon + tooltip; menu: language, mode, settings, autostart, quit]
```

### 1. Trigger layer

- Windows: `WH_KEYBOARD_LL` hook via `windows` crate + message pump (thread with tao event loop). Callback minimal; irrelevant events → `CallNextHookEx` (pass-through, no input delays). Right Ctrl (`VK_RCONTROL`) is ordinary keyDown/keyUp.
- macOS: `CGEventTap` (`core-graphics` + `objc`); requires Accessibility (newer macOS: also Input Monitoring). Right Cmd = ordinary keyDown/keyUp. Fn/Globe for double-tap arrives as flagsChanged — separate detection branch.
- Double-tap (default): two presses of same key < ~350 ms apart, release between presses. Configurable; default RControl / RCommand. False triggers: worst case extra recording that ends silently (all events pass through, nothing swallowed).
- Hold-to-talk: keyDown → start, keyUp → stop. Same infrastructure.
- Custom combination: `RegisterHotKey` (Win) / `RegisterEventHotKey` (macOS, Carbon — no Accessibility permission). Recorder in settings: capture next combination via the same hook. System-reserved combinations (Alt+Space on Win, Cmd+Space on macOS) validated and not offered.
- Trigger settings in config, applied live (hook/hotkey re-registration).

### 2. Audio layer (`cpal`)

- Device enumeration (settings selection), default input.
- Native rate → 16 kHz mono f32. Prefer `supported_input_configs` at 16 kHz, else resampler.
- Ring buffer → `Vec<f32>` on stop. Length guard `maxRecordSec` (default 120, range 10–600); at limit: soft stop + transcription.
- Device errors (switch/disconnect during recording): handled, no crash.

### 3. Recognition layer (`tinyasr`)

- Models as Tauri resources (~38 MB gz). First run: unpack to app-data dir (flate2, async; "preparing models" tray status). Integrity check.
- `tinyasr_load_file` + `tinyasr_set_para_file` + `tinyasr_set_threads(m, perf_cores)` (macOS: `hw.perflevel0.physicalcpu`; Windows: logical cores, cap at 4).
- Model resident permanently (~120 MiB RAM), lazy load in background at startup.
- Language: `tinylid_detect` on recording; "no speech"/low confidence → settings language (default ru).
- v1: file mode (buffer → push → finish → drain → concatenate words).
- v2 (later): streaming session — partial preview in overlay + auto-stop on `eou`.
- Optional (v2, off by default): download additional language packages from HF.

### 4. Text injection layer

- Primary: `enigo::Enigo::text()` (Win: SendInput `KEYEVENTF_UNICODE`; macOS: CGEvent unicode). Long texts in chunks with small delays.
- Fallback ("paste from clipboard" setting): save clipboard → Ctrl/Cmd+V → restore.
- Limitations: secure desktop (Win), raw-input games, some IMEs.

### 5. Tray and settings

- Tauri tray API. State icons: idle / recording / processing (3 PNGs) + dynamic tooltip ("TinyDict: recording…", "TinyDict: recognizing…", "TinyDict: ready"). Optional: recording icon pulse on timer.
- Tray menu: status, language (auto/en/ru/uk), trigger mode (double-tap/hold/combo), settings, autostart, quit.
- Settings window (minimal HTML): combination recorder / double-tap key selection, mode (toggle/hold), language, injection method, max recording length (10–600 s), microphone, autostart, "Buy me a coffee" link + About with attribution (tinyasr/models Apache-2.0).
- Config: JSON in config-dir (Tauri path API), hot reload:

```jsonc
{
  "trigger": {
    "mode": "doubletap",            // doubletap | hold | combo
    "doubleTapKey": "RControl",     // Win; macOS: "RCommand"
    "combo": "Ctrl+Alt+Space",      // for mode=combo
    "holdKey": "RControl"           // for mode=hold
  },
  "maxRecordSec": 120,
  "language": "auto",               // auto | en | ru | uk
  "injection": "type",              // type | paste
  "micDevice": "default",
  "autostart": false
}
```

### 6. Permissions and packaging

- macOS: Info.plist `NSMicrophoneUsageDescription`; `AXIsProcessTrusted` check + deeplink to System Settings (CGEventTap and synthetic typing); `.app` bundle; ad-hoc signing for personal use, Developer ID + notarization for distribution.
- Windows: Tauri bundling (NSIS/MSI, models inside ~38 MB → installer ~45–50 MB); autostart via `tauri-plugin-autostart` (registry Run); no special permissions; SmartScreen — optional signing.

## Milestones

- **M0 — Skeleton**: create-tauri-app; tray + menu + state icons; config; Win/macOS build from CI (Rust ≥ 1.85).
- **M1 — Audio→text core**: cpal capture, resample, model bundle + unpack, tinyasr file session, tinylid, `maxRecordSec` guard; CLI harness "record 5 s → transcribe → type out" for UI-less tests.
- **M2 — Hook infrastructure + toggle**: LL-hook (Win) / CGEventTap (mac); double-tap default (RControl/RCommand); custom combinations + recorder; state machine idle→recording→processing→inject→idle; tray icons/tooltip.
- **M3 — Injection + settings**: enigo, clipboard fallback, settings window (all config fields), persistence, hot-reload.
- **M4 — Hold-to-talk**: hold mode on same hook infrastructure; macOS permission warnings; key validation (system-reserved keys).
- **M5 — Packaging**: MSI/NSIS with bundled models, `.app`, autostart, About with attribution, readme on installation and permissions.
- **M6 — Testing and tuning**: injection matrix (Chrome/Firefox/VS Code/Notepad/Word/Telegram Desktop/terminals), latency/RAM/CPU measurements, edge cases (no microphone, silence, music → tinylid fallback, device switch, length limit).
- **M7 — Wake word (voice activation)**: on-demand "listening" mode (tray toggle): continuous mic → streaming tinyasr `Session` (VAD-gated, beam 1, low_cpu) → normalized + phonetic (espeak-ng IPA) phrase matching → recording start; optional stop-by-voice during recording (tap of the recording stream into a monitor session). Config: `wakeWord.{phrase, stopPhrase, stopByVoice, phonetic}`. Data: `models/espeak-data.tgz` (en/ru/uk subset, ~5 MB gz, generated by `scripts/fetch-espeak-data.sh`). Harness: `wakeword` (bench: synthetic audio → Session → matcher, CPU/RTF/latency) and `wakeword-live` (real mic). Validated on real speech (YouTube + ground-truth captions: TED-Ed en with author captions; Shukshin ru audiobook): recognition near-verbatim, multi- and single-word phrases detect, zero false triggers, mid-batch matching required (phrase completes inside a multi-sentence commit), session language pinned by phrase script (multi-language sessions mis-pick on short utterances and cost an extra pass per language). Idle ~0.07 cpu-s/audio-s; speech 0.24–0.55 cpu-s/audio-s (ru+uk session worst case; `lang` override pins one). Detection latency = pause-head (0.24–0.48 s after phrase + pause); pause-free continuous narration: commits batch (measured ~13 s worst case) — guidance: say the phrase and pause.

## Resource budget

- RAM: ~150–200 MB (app ~30–60 MB + model ~120 MiB resident).
- Disk: ~38 MB models (in installer) + ~10 MB binary. No GPU.
- Latency: 10 s phrase → transcription 0.1–0.3 s (40–150× realtime); "release/second press → text" < 1 s.

## Licenses — findings and decision

Facts (verified 29.12.2026):

- crates.io `tinyasr` v0.1.0: `license = "GPL-3.0-or-later"`, tarball contains full GPL-3.0 text.
- GitHub main (current): LICENSE = Apache-2.0, Cargo.toml `license = "Apache-2.0"`; HF card and models — Apache-2.0. Author relicensed after publishing the crate (published 16.12.2026, "dirty" vcs snapshot).

Difference:

- Personal use (own machine, no distribution): none — neither GPL nor Apache-2.0 imposes obligations for private use.
- Distribution (installer, GitHub Releases, etc.):
  - GPL-3.0: copyleft — distributed work as a whole must be GPL-3.0, with source-code provision.
  - Apache-2.0: permissive — TinyDict code need not be open; obligations: include license copy, keep copyright/attribution notices, mark modified files.
- Donations ("Buy me a coffee"): legal under both. Apache §9 explicitly allows charging for support; GPL allows selling (freedoms concern source code only). Donations do not affect licensing.

Decision (adopted: open-source project, copyleft not a concern):

1. Dependency: crates.io `tinyasr = "0.1.0"` (GPL-3.0-or-later), no git pinning.
2. TinyDict under GPL-3.0-or-later — copyleft satisfied by publishing source.
3. Models bundled (Apache-2.0): distributing with a GPL-3.0 work is allowed (Apache-2.0 compatible with GPL-3.0); include LICENSE + attribution in About.
4. "Buy me a coffee": legal under GPL-3.0 (GPL does not prohibit selling/collecting donations; donations voluntary, affect nothing).
5. Optional: notify author about the license discrepancy between crates.io and repo (nice-to-have, not a blocker).

## Risks

1. Double-tap of Right Cmd/Ctrl: false triggers on very fast repeated modifier presses. Mitigation: ~350 ms window + release required between presses + pass-through (worst case: extra recording). Fn/Globe (user-selected): separate flagsChanged branch.
2. LL-hook/CGEventTap must not add input delays — minimal callback, pass-through for irrelevant events; test with real machine input.
3. Injection reliability (enigo/SendInput/CGEvent) varies by app → test matrix + clipboard fallback.
4. tinyasr edition 2024 → hard Rust 1.85 minimum in toolchain/CI.
5. tinyasr 0.1.0 on crates.io: GPL-3.0-or-later; fine for an open-source GPL project. On version updates, check the new crate version's license (author has already changed it once).
6. Win/macOS cannot be run in this Linux environment: Windows target verifiable via cargo-xwin (`cargo check --target x86_64-pc-windows-msvc`); macOS-specific code (CGEventTap, flagsChanged) and real UX testing — only on the user's machine.

## Open questions

Key decisions made (v3). Remaining, resolved during work:

- Exact double-tap interval (starting value ~350 ms) — tune on real machines in M6.
- Notifying author about license discrepancy — optional, not a blocker.
