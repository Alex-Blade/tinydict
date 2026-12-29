# Plan: TinyDict — a tray voice-input app on TinyASR (Windows/macOS)

Working title: **TinyDict** (can be changed). A lightweight system app: global
trigger → microphone recording → TinyASR transcription → text injection into the focused field of any
application. State is indicated by the tray icon.

## Decisions (adopted, plan v3)

| Question | Decision |
|---|---|
| Stack | **Tauri v2** (Rust backend + minimal frontend for the settings window) |
| Default trigger | **Double press of a rare key**: Right Ctrl (Windows) / Right Cmd (macOS). Configurable |
| Custom combination | Any classic combination (RegisterHotKey / RegisterEventHotKey) + a recorder in settings |
| Modes | toggle (v1) + hold-to-talk (v1.1) on shared hook infrastructure |
| Max recording length | **120 s by default, configurable** (range 10–600 s) |
| Languages | **en-ru-uk** package + **tinylid** (auto-detection) |
| Models | **Bundled in the installer** (~38 MB gz), unpacked on first run |
| Text injection | typing synthesized keystrokes (enigo), fallback — clipboard |
| Start/stop sound | **Not needed** — indicated by the tray icon: idle / recording / processing + tooltip |
| License | TinyDict — open-source project under **GPL-3.0-or-later**; `tinyasr` dependency from crates.io (same license); Apache-2.0 models bundled with LICENSE |

## Confirmed facts about the environment

- The `tinyasr` crate v0.1.0 on crates.io (published 16.12.2026) — **GPL-3.0-or-later** (the
  tarball contains the full GPL text). Current GitHub main and the HF card — Apache-2.0 (the author
  relicensed after publishing). Decision: the project is open-source, copyleft is not a concern →
  use **crates.io `tinyasr = "0.1.0"`**, license TinyDict under **GPL-3.0-or-later**.
- Edition 2024 → **Rust ≥ 1.85** required in the toolchain and CI. The crate has zero dependencies.
- API (include/tinyasr.h): input — **mono float 16 kHz [-1, 1]**; one language per recognition;
  modes: streaming (`tinyasr_session_*`, commit/partial/replace/eou events) and file
  (`tinyasr_file_new/push/finish/next`, bounded RAM ~2–3 MiB); `tinyasr_load_file(asr, vad)`
  expects an unpacked `.tzf`; `tinyasr_set_threads(m, n)`; `tinyasr_set_para_file` (tinypar).
- tinylid — part of the same library: `tinylid_detect(lid, pcm, n, "en,ru,uk", lang, len, &p)`.
- Model files (HF TelegramMessenger/TinyASR, models/):
  - `en-ru-uk.tzf.gz` — 33.4 MB; `silero_vad.onnx.gz` — 1.9 MB;
    `tinylid.bin.gz` — 3.9 MB; `tinypar.tpar.gz` — 0.7 MB. Total ~38 MB.
  - The models are Apache-2.0 (explicit in the repo LICENSE and on HF). Bundled with the app: include
    LICENSE + attribution in "About" (Telegram Messenger / Dmytro Karaush; YODAS v3 dataset, CC BY 3.0).

## Architecture

```
[trigger: LL-hook/CGEventTap → double-tap | hold | custom combo]
        │ start/stop
[cpal: microphone capture → resample 16k mono f32 → buffer, guard ≤ maxRecordSec]
        │ on stop
[tinyasr: tinylid_detect → lang; file session → JSON events → text]
        │
[injection: enigo text() → fallback clipboard+Ctrl/Cmd+V]
        │
[tray: idle/recording/processing icon + tooltip; menu: language, mode, settings, autostart, quit]
```

### 1. Trigger layer (hook infrastructure — the core of v1)
- **Windows**: WH_KEYBOARD_LL hook via the `windows` crate + message pump (thread with a tao event loop).
  The callback is minimal; all irrelevant events go to CallNextHookEx (pass-through, no input
  delays). Right Ctrl (VK_RCONTROL) is an ordinary keyDown/keyUp.
- **macOS**: CGEventTap (`core-graphics` + `objc`), requires Accessibility (on newer macOS
  also Input Monitoring). Right Cmd appears in CGEventTap as an ordinary keyDown/keyUp
  (modifiers produce full press events). If the user picks the Fn/Globe key for double-tap
  — it arrives as flagsChanged and needs a separate detection branch.
- **Double-tap (default)**: two presses of the same key < ~350 ms apart, with a release between
  presses. The key is configurable (default: RControl / RCommand). Right Cmd is rare as a
  modifier; false triggers are unlikely, worst case — an extra recording that
  ends silently (all events are pass-through, nothing is swallowed).
- **Hold-to-talk**: keyDown → start recording, keyUp → stop (on the same infrastructure).
- **Custom combination**: RegisterHotKey (Win) / RegisterEventHotKey (macOS, Carbon —
  without the Accessibility permission). A recorder in the settings window: capture the next combination
  via the same hook. Combinations already taken by the system (Alt+Space on Win, Cmd+Space on macOS) —
  validate and do not offer them.
- All trigger settings live in the config and are applied on the fly (hook/hotkey re-registration).

### 2. Audio layer (`cpal`)
- Device enumeration (selection in settings), default input.
- Capture at the native rate → resample to 16 kHz mono f32 (first try
  `supported_input_configs` at 16 kHz; otherwise `rubato`/a simple 48k→16k resampler).
- Ring buffer → `Vec<f32>` on stop. **Length guard: `maxRecordSec` (default 120,
  configurable 10–600)**; when the limit is reached — soft stop + transcription.
- Device errors (switching/disconnecting during recording) — handled gracefully, no crash.

### 3. Recognition layer (`tinyasr`)
- Models are bundled as Tauri resources (~38 MB gz). First run: unpack into the app-data dir
  (flate2, asynchronously; "preparing models" status in the tray tooltip). Integrity check.
- `tinyasr_load_file` + `tinyasr_set_para_file` + `tinyasr_set_threads(m, perf_cores)`
  (macOS: `hw.perflevel0.physicalcpu`; Windows: logical cores, can be capped at 4).
- The model is kept loaded permanently (~120 MiB RAM), lazily loaded in the background at startup.
- Language: `tinylid_detect` on the recording; "no speech"/low confidence → the language from settings (default ru).
- v1: file mode (buffer → push → finish → drain → concatenate words into text).
- v2 (later): streaming session — partial preview in an overlay + auto-stop on `eou`.
- Optional (v2, off by default): download additional language packages from HF.

### 4. Text injection layer
- Primary path: `enigo::Enigo::text()` (Win: SendInput KEYEVENTF_UNICODE; macOS: CGEvent unicode).
- Long texts — in chunks with small delays.
- Fallback ("paste from clipboard" setting): save clipboard → Ctrl/Cmd+V → restore.
- Document the limitations: secure desktop (Win), raw-input games, some IMEs.

### 5. Tray and settings
- Tauri tray API. **State icons: idle / recording / processing** (3 PNGs) + dynamic
  tooltip ("TinyDict: recording…", "TinyDict: recognizing…", "TinyDict: ready").
  Optional: light "pulsing" of the recording icon on a timer.
- Tray menu: status, language (auto/en/ru/uk), trigger mode (double-tap/hold/combo),
  settings, autostart, quit.
- Settings window (minimal HTML): combination recorder / double-tap key selection,
  mode (toggle/hold), language, injection method, **max recording length (10–600 s)**, microphone,
  autostart, a "Buy me a coffee" link + an "About" section with attribution (tinyasr/models Apache-2.0).
- Config: JSON in the config-dir (tauri path API), hot reload on change:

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
- **macOS**: Info.plist `NSMicrophoneUsageDescription`; `AXIsProcessTrusted` check +
  deeplink to System Settings (needed for CGEventTap and synthetic typing); `.app` bundle;
  ad-hoc signing for personal use, Developer ID + notarization for distribution.
- **Windows**: Tauri bundling (NSIS/MSI, models inside ~38 MB → installer ~45–50 MB);
  autostart — `tauri-plugin-autostart` (registry Run); no special permissions needed;
  SmartScreen — optional signing.

## Milestones (v3)

- **M0 — Skeleton**: create-tauri-app; tray + menu + state icons; config; building for
  Win/macOS from CI (rust ≥ 1.85).
- **M1 — Audio→text core**: cpal capture, resample, model bundle+unpack, tinyasr
  file session, tinylid, maxRecordSec guard; CLI harness "record 5 s → transcribe →
  type it out" for UI-less tests.
- **M2 — Hook infrastructure + toggle**: LL-hook (Win) / CGEventTap (mac); double-tap
  default (RControl/RCommand); custom combinations + recorder; state machine
  idle→recording→processing→inject→idle; tray icons/tooltip.
- **M3 — Injection + settings**: enigo, clipboard fallback, settings window (all fields from the
  config above), persistence, hot-reload.
- **M4 — Hold-to-talk**: hold mode on the same hook infrastructure; macOS
  permission warnings; key validation (system-reserved keys).
- **M5 — Packaging**: MSI/NSIS with bundled models, .app, autostart, About with
  attribution, readme on installation and permissions.
- **M6 — Testing and tuning**: injection matrix (Chrome/Firefox/VS Code/Notepad/Word/
  Telegram Desktop/terminals), latency/RAM/CPU measurements, edge cases (no microphone,
  silence, music → tinylid fallback, device switch, length limit).
- **M7 — Wake word (voice activation)**: on-demand "listening" mode (tray toggle):
  continuous mic → streaming tinyasr `Session` (VAD-gated, beam 1, low_cpu) →
  normalized + phonetic (espeak-ng IPA) phrase matching → recording start;
  optional stop-by-voice during recording (tap of the recording stream into a
  monitor session). Config: `wakeWord.{phrase, stopPhrase, stopByVoice, phonetic}`.
  Data: `models/espeak-data.tgz` (en/ru/uk subset, ~5 MB gz, generated by
  `scripts/fetch-espeak-data.sh`). Harness: `wakeword` (bench: synthetic audio →
  Session → matcher, CPU/RTF/latency) and `wakeword-live` (real mic).
  Validated on real speech (YouTube + ground-truth captions: TED-Ed en with
  author captions; Shukshin ru audiobook): recognition near-verbatim, multi-
  and single-word phrases detect, zero false triggers, mid-batch matching
  required (phrase completes inside a multi-sentence commit), session language
  pinned by phrase script (multi-language sessions mis-pick on short
  utterances and cost an extra pass per language). Idle ~0.07 cpu-s/audio-s;
  speech 0.24–0.55 cpu-s/audio-s (ru+uk session is the worst case; `lang`
  override pins one). Detection latency = pause-head (0.24–0.48 s after the
  phrase + pause); on pause-free continuous narration commits batch (measured
  ~13 s worst case) — guidance: say the phrase and pause.

## Resource budget

- RAM: ~150–200 MB (app ~30–60 MB + model ~120 MiB resident).
- Disk: ~38 MB models (in the installer) + ~10 MB binary. No GPU needed.
- Latency: a 10 s phrase → transcription 0.1–0.3 s (40–150× realtime); "release/second
  press → text" < 1 s.

## Licenses — findings and decision

**Facts (verified 29.12.2026):**
- crates.io `tinyasr` v0.1.0: `license = "GPL-3.0-or-later"`, the tarball contains the full GPL-3.0 text.
- GitHub main (current): LICENSE = Apache-2.0, Cargo.toml `license = "Apache-2.0"`;
  the HF card and models — Apache-2.0. That is, the author relicensed the project after publishing the
  crate (published 16.12.2026, a "dirty" vcs snapshot).

**Does the difference matter?**
- **Personal use** (your own machine, no distribution): no difference — neither GPL nor
  Apache-2.0 imposes obligations for private use.
- **Distribution** (publishing the installer, GitHub Releases, etc.): the difference matters.
  - GPL-3.0 — copyleft: the distributed work as a whole must be GPL-3.0, with an obligation to provide
    the application's source code.
  - Apache-2.0 — permissive: TinyDict's code need not be open; obligations — include
    a copy of the license, keep copyright/attribution notices, mark modified files.
- **Buy-me-a-coffee / donations**: legal under both licenses. Apache §9 explicitly allows
  charging for support; GPL also allows selling (the freedoms only concern
  source code). Donations do not affect the licensing scheme.

**Decision for the plan (adopted: the project is open-source, copyleft is not a concern):**
1. Dependency — **crates.io `tinyasr = "0.1.0"`** (GPL-3.0-or-later), no git pinning.
2. TinyDict is licensed under **GPL-3.0-or-later** — copyleft satisfied by publishing
   the project's source code.
3. Models are bundled (Apache-2.0): distributing them together with a GPL-3.0 work is allowed
   (Apache-2.0 is compatible with GPL-3.0); include LICENSE + attribution in About.
4. Buy-me-a-coffee — legal under GPL-3.0 (GPL does not prohibit selling/collecting
   donations; donations are voluntary and affect nothing).
5. Optional: notify the author about the license discrepancy between crates.io and the repo
   (nice-to-have, not a blocker).

## Risks

1. Double-tap of Right Cmd/Ctrl: false triggers on very fast repeated presses of the
   modifier key; mitigation — ~350 ms window + requiring a release between presses +
   pass-through (worst case — an extra recording). Fn/Globe (if the user picks it themselves) —
   a separate flagsChanged detection branch.
2. LL-hook/CGEventTap must not introduce input delays — minimal callback, pass-through
   for irrelevant events; test with real machine input.
3. Injection reliability (enigo/SendInput/CGEvent) varies by app →
   test matrix + clipboard fallback.
4. tinyasr edition 2024 → hard minimum of Rust 1.85 in the toolchain/CI.
5. tinyasr 0.1.0 on crates.io — GPL-3.0-or-later; for an open-source GPL project this is fine.
   On version updates, check the license of the new crate version (the author has already changed it once).
6. Win/macOS cannot be run in this Linux environment: the Windows target can be verified via
   cargo-xwin (`cargo check --target x86_64-pc-windows-msvc`), but macOS-specific code
   (CGEventTap, flagsChanged) and real UX testing — only on the user's machine.

## Open questions

All key decisions are made (v3). What remains is minor, resolved during the work:
- The exact double-tap interval (starting value ~350 ms) — to be tuned on real
  machines in M6.
- Notifying the author about the license discrepancy — optional, not a blocker.