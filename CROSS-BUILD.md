# Cross-Building TinyDict for All Platforms (from a Linux Host)

Documentation for rebuilding on a new machine. This describes the real experience:
host — Debian 12 (bookworm), all targets were built with cross-compilation, except Linux.

## Summary

| Platform | Target | Method | Status |
|---|---|---|---|
| Windows x64 | `x86_64-pc-windows-msvc` | `cargo-xwin` + `clang-cl` shim | **recommended** |
| Windows x64 | `x86_64-pc-windows-gnu` | mingw-w64 | ❌ do not use (see §1.3) |
| macOS x64/arm64 | `x86_64/aarch64-apple-darwin` | `zig cc` | works |
| Linux x64 | host | native | works |

Artifacts are placed in `dist/` (in .gitignore). Models are required for the
bundles: `bash scripts/fetch-models.sh` (~39 MB, gitignored).

For a **release** — one self-contained file per platform — run
`bash scripts/make-release.sh` after `build-all.sh`. It assembles `release/`
(Linux AppImage · Windows exe with the models embedded · macOS `.app` zipped
per arch). `release/` is gitignored; upload the files as release assets.

> On native hosts (Windows/macOS) there are ready-made build scripts with signing:
> `scripts/build-windows.ps1`, `scripts/build-macos.sh` — see `SIGNING.md`.
>
> On a Linux host everything below is automated by **`scripts/build-all.sh`**
> (`TARGETS=linux,windows,macos` by default; subset via `TARGETS=windows,macos`).

---

## 0. Setting Up a New Machine

```sh
# Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/bin/env"
rustup target add x86_64-pc-windows-msvc x86_64-apple-darwin aarch64-apple-darwin

# CLI
cargo install tauri-cli --version "^2"
cargo install cargo-xwin

# System dependencies (Debian/Ubuntu)
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libxdo-dev libasound2-dev libssl-dev \
  curl wget file nsis mingw-w64 llvm

# zig 0.14.1 for macOS cross-building (and as the clang-cl shim for xwin)
cd /opt  # or anywhere
curl -sSL --fail -o zig.tar.xz https://ziglang.org/download/0.14.1/zig-x86_64-linux-0.14.1.tar.xz
tar -xf zig.tar.xz
sudo ln -sf /opt/zig-x86_64-linux-0.14.1/zig /usr/local/bin/zig

# clang-cl shim (required by cargo-xwin: see §1.2)
sudo cp <repo>/scripts/clang-cl-shim.sh /usr/local/bin/clang-cl
sudo chmod +x /usr/local/bin/clang-cl

# Models
bash scripts/fetch-models.sh
```

Optional (for demystifying crashes): `cargo install rustfilt`.

---

## 1. Windows

### 1.1 Recommended path: MSVC via cargo-xwin

```sh
cd src-tauri
XWIN_ARCH=x86_64 RUSTFLAGS="-C target-feature=+crt-static" \
  cargo xwin build -p tinydict --release --target x86_64-pc-windows-msvc \
  --features embedded-models
cargo tauri bundle -t x86_64-pc-windows-msvc --features embedded-models
```

Result:
- `target/x86_64-pc-windows-msvc/release/bundle/nsis/TinyDict_0.1.0_x64-setup.exe`
- `target/x86_64-pc-windows-msvc/release/tinydict.exe` — **standalone**:
  static CRT (`+crt-static`) + static `WebView2LoaderStatic.lib`, no sidecar
  DLLs; with `--features embedded-models` the model bundle is compiled in as
  well, so this single exe is the complete Windows release (nothing beside it).

Notes:
- The first `cargo-xwin` run downloads Windows SDK + CRT (cached in `~/.cargo-xwin`…
  actually in the xwin cache; internet required).
- `+crt-static` is not mandatory, but it yields a standalone exe with no dependency on
  `vcruntime140.dll`.
- Signing is absent (impossible on a Linux host) — SmartScreen will
  warn; this is expected.
- `cargo tauri bundle` bundles the already-built exe (the tauri CLI does not run
  `cargo build` itself); on code changes run `cargo xwin build` first.

### 1.2 Why the clang-cl shim is needed

`tauri-build` → `tauri-winres` → `embed-resource` runs the `.rc` file through a C
preprocessor (cc-rs) before compiling it. For the `*-pc-windows-msvc` target
on a non-Windows host, cc-rs looks for **clang-cl**, which Debian does not package.
Additionally, `tauri-winres` compiles the `.rc` with **`llvm-rc`** on any
non-Windows host — it must be in PATH (`apt install llvm`).

`scripts/clang-cl-shim.sh` (installed as `/usr/local/bin/clang-cl`) converts
cl flags and triples into a form understood by `zig cc`:
- `/imsvc <path>` → dropped (zig ships its own windows headers);
- `--target=x86_64-pc-windows-msvc` → `x86_64-windows-msvc` (zig does not know `pc-`).

### 1.3 Why NOT `x86_64-pc-windows-gnu` (the story and the pitfalls)

Symptom: the exe segfaults (0xC0000005) **before `main()`** — no log, no tray,
no canary file. Analysis via Windows Error Reporting (`.dmp` + Event Viewer):
crash in the mingw-CRT TLS initialization (`mov 0xb0(%rax),%rdx` after reading the TLS array
from `%gs:0x58`), called from the CRT startup.

Cause: Debian's default `x86_64-w64-mingw32-gcc` uses the **win32 thread
model** (`/usr/lib/gcc/x86_64-w64-mingw32/12-win32/`); Rust std for
`windows-gnu` requires posix/seh threads for correct TLS. The
`x86_64-w64-mingw32-gcc-posix` variant does not help either (same crash, verified).
Tauri itself marks `windows-gnu` as experimental.

Conclusion: use MSVC (§1.1). If gnu is really needed — the full list of pitfalls:
1. Linker: `RUSTFLAGS="-C linker=x86_64-w64-mingw32-gcc-posix"` (or
   symlink the default gcc to the posix variant; note that `cargo tauri build`
   may not pick up the env linker — check the size of `.text`).
2. Resources: `llvm-rc` must be in PATH (`apt install llvm`, symlink).
3. NSIS: `apt install nsis`; NSIS 3.08 (Debian 12) lacks
   `Win/RestartManager.nsh` (tauri-bundler ≥2.10 requires it):
   ```sh
   curl -sSL -o /usr/share/nsis/Include/Win/RestartManager.nsh \
     https://raw.githubusercontent.com/nsis-dev/nsis/master/Include/Win/RestartManager.nsh
   ```
4. `WebView2Loader.dll`: the gnu target imports it dynamically (unlike the
   msvc static build). It is already added to the repository (`src-tauri/webview2/`) and to
   `bundle > resources` — the installer places it next to the exe.
5. tauri-build bug: for the gnu target, the `WebView2Loader.dll` copy step
   computes the path using the old Cargo layout and fails with ENOENT. Workaround: create
   `target/<triple>/<profile>/build/build/webview2-com-sys/out/x64/` and put
   `WebView2Loader.dll` there (from crate `webview2-com-sys/<ver>/x64/`) before building.

### 1.4 Crash analysis on Windows (the method that worked)

1. Event Viewer → Application Error: faulting module + **offset** + exception code.
2. PE timestamp of the binary (`objdump -p exe | grep Time/Date`, unix time) —
   verify that the crashed exe is the current build.
3. Reproduce the layout: rebuild the same source with the same profile.
   **Important**: `strip = true/false` changes code generation (`.text` differs!) —
   mapping offsets requires a binary with the same profile; add symbols
   via `strip = false` only if you accept that the offsets will shift.
4. Mapping offset → function: `.pdata` (the RUNTIME_FUNCTION table) gives function boundaries
   even in a stripped exe; then `objdump -d` + analysis of call targets
   (thunks → imports via parsing the PE import directory).
5. Minidump (`.dmp`): streams Exception(6)/ModuleList(4)/ThreadList(3);
   exception address − module base = RVA.

---

## 2. macOS (cross-building from Linux)

The tools live in the repository:
- `scripts/zigcc.sh` — clang→zig wrapper: parses `--target=`/`-arch`/
  `-mmacosx-version-min` (normalizes the version to 2 components), adds
  `-isystem <zig>/lib/libc/include/any-macos-any` (for versioned
  aarch64 targets zig otherwise cannot find `objc/*.h`), `-L`/`-F` pointing to
  `scripts/macos-stubs/`, and `-Wl,-undefined,dynamic_lookup` (lld-macho does not
  support `suppress`; dynamic_lookup lets dyld resolve symbols
  at runtime).
- `scripts/macos-stubs/` — stubs zig lacks: `libiconv.tbd`,
  `libobjc.tbd` and `frameworks/<Name>.framework/<Name>.tbd` (CoreGraphics,
  CoreFoundation, Carbon, ApplicationServices, AudioToolbox, CoreAudio,
  WebKit, CoreVideo, AppKit, Foundation).

Build:

```sh
cd src-tauri
export CC_x86_64_apple_darwin=<repo>/scripts/zigcc.sh
export CC_aarch64_apple_darwin=<repo>/scripts/zigcc.sh
export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER=<repo>/scripts/zigcc.sh
export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=<repo>/scripts/zigcc.sh
cargo tauri build --target x86_64-apple-darwin
cargo tauri build --target aarch64-apple-darwin
```

Important: `CC_*` only covers C compilation (cc-rs); **linking** requires
`CARGO_TARGET_<TRIPLE>_LINKER` — otherwise rustc invokes the system `cc` (Debian gcc)
and fails on `-framework`/`-arch`.

Bundles: tauri-bundler cannot create `.app`/`.dmg` on a Linux host
(silently ignores it). `scripts/make-appbundle.sh` assembles a minimal `.app`:

```sh
bash scripts/make-appbundle.sh target/x86_64-apple-darwin/release/tinydict x86_64 dist/x64tmp
# → dist/x64tmp/TinyDict.app (Info.plist, icon, models in Contents/Resources)
```

Models are placed in `Contents/Resources` — that is where `resource_dir()` will find them
(`ensure_models` unpacks the gz into the app-data dir on first run).

Cross-build limitations:
- `minos` comes out as 11.0 (zig's floor) instead of the declared 10.15;
- no signing/notarization (Gatekeeper will block until it is signed or
  opened via "Open" in the properties).

---

## 3. Linux (native)

```sh
cd src-tauri && cargo tauri build
```

→ deb, rpm, AppImage, pacman-tar.gz in `target/release/bundle/`.
Dependencies — see §0.

---

## 4. Diagnostics Built into the Application

All artifacts include:
- **canary**: `startup-canary.txt` (next to the exe and in the config-dir) — written by the
  very first instruction of `main()`. No file → crash before `main()` (loader/CRT).
- **log**: `<config-dir>/tinydict.log`
  (Windows: `%APPDATA%\dev.tinydict.desktop\`, Linux: `~/.config/...`,
  macOS: `~/Library/Application Support/...`). Written before any tauri code.
- **panic hook**: panics are written to the log (GUI app without a console).
- **fatal dialog**: if `tauri::run` returns an error — MessageBox (Windows)
  with the text and the path to the log.

Key log lines for troubleshooting:
```
tinydict: log → ...                       # logger is alive
tinydict: startup v... (pid ...)          # main reached
tinydict: config/resources/app_data=...   # paths
tinydict: tray ready                      # tray created
tinydict: ASR models loaded (N threads)
tinydict: trigger installed
tinydict: trigger: HoldStart (state=...)  # trigger events
tinydict: recording: microphone=...       # selected device
tinydict: recording: config ... Hz, ...   # stream config
tinydict: recording: N discontinuity buffers (xrun)   # glitches (do not abort recording)
tinydict: record: output (stop|limit|error), raw_samples=N
tinydict: recording finished: N samples (X.XX c @ 16 kHz)
```

---

## 5. Code Fixes Made During the Build (summary)

| File | Fix |
|---|---|
| `src-tauri/src/main.rs` | file logger, canary, panic hook, fatal dialog; `TinyDictState` is managed **before** `build_menu` (otherwise "state() called before manage()" panic); `sync_autostart` is reconciled with the real registry state (otherwise `disable()` on a non-existent entry → os error 2) |
| `crates/tinydict-core/src/engine.rs` | `PreparingModels → Idle` transition after model loading (otherwise trigger/toggle are ignored forever); toggle for DoubleTap/Combo while Recording (second press — stop); logging of trigger events and recording duration |
| `crates/tinydict-core/src/audio.rs` | `Error::Xrun` (WASAPI discontinuity buffers, virtual microphones like Steam's) is no longer fatal — it is counted and ignored; fatal errors are returned with the real cause instead of "too little audio recorded"; logging of the recording config and exit reason |
| `ui/*` | microphone selection: "Default (system)" as a separate option + device list + ⟳ refresh button + empty-state |
| `src-tauri/tauri.conf.json` | `WebView2Loader.dll` in bundle resources (needed by the gnu target; the msvc static build does not use it — harmless) |
| `src-tauri/webview2/WebView2Loader.dll` | vendored x64 loader for the gnu build |

---

## 6. New Machine Checklist (brief)

Or simply run `bash scripts/build-all.sh` after §0 (it performs all steps below,
collects artifacts into `dist/`, and fetches models if missing).

```sh
# 0. toolchains (§0), models
bash scripts/fetch-models.sh

# 1. Linux
cd src-tauri && cargo tauri build

# 2. Windows (MSVC/xwin)
XWIN_ARCH=x86_64 RUSTFLAGS="-C target-feature=+crt-static" \
  cargo xwin build -p tinydict --release --target x86_64-pc-windows-msvc
cargo tauri bundle -t x86_64-pc-windows-msvc

# 3. macOS (zig)
export CC_x86_64_apple_darwin=.../scripts/zigcc.sh CC_aarch64_apple_darwin=.../scripts/zigcc.sh \
       CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER=.../scripts/zigcc.sh \
       CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=.../scripts/zigcc.sh
cargo tauri build --target x86_64-apple-darwin
cargo tauri build --target aarch64-apple-darwin
bash scripts/make-appbundle.sh target/x86_64-apple-darwin/release/tinydict x86_64 dist/x64tmp
bash scripts/make-appbundle.sh target/aarch64-apple-darwin/release/tinydict aarch64 dist/arm64tmp
```

Post-build check (Windows): run → `startup-canary.txt` next to the exe +
log in `%APPDATA%\dev.tinydict.desktop\tinydict.log` → tray icon →
double press of Right Ctrl (or hold in hold mode) → text in the active field.