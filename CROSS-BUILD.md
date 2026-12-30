# Cross-building from Linux

Host: Debian 12. Linux target: native. Windows/macOS targets: cross-compiled.

## Targets

| Platform | Target | Method | Status |
|---|---|---|---|
| Windows x64 | `x86_64-pc-windows-msvc` | `cargo-xwin` + `clang-cl` shim | Use this |
| Windows x64 | `x86_64-pc-windows-gnu` | mingw-w64 | Do not use (§1.3) |
| macOS x64/arm64 | `x86_64`/`aarch64-apple-darwin` | `zig cc` | Works |
| Linux x64 | host | native | Works |

- Artifacts: `dist/` (gitignored).
- Release assembly: `bash scripts/make-release.sh` after `scripts/build-all.sh`. Output: `release/` (gitignored): Linux AppImage, Windows exe with embedded models, macOS `.app` zipped per arch.
- Native hosts: `scripts/build-windows.ps1`, `scripts/build-macos.sh` — see `SIGNING.md`.
- Linux host automation: `scripts/build-all.sh` (`TARGETS=linux,windows,macos` by default; subset via `TARGETS=windows,macos`).

## 0. Setup

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/bin/env"
rustup target add x86_64-pc-windows-msvc x86_64-apple-darwin aarch64-apple-darwin

cargo install tauri-cli --version "^2"
cargo install cargo-xwin

sudo apt-get install -y \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libxdo-dev libasound2-dev libssl-dev \
  curl wget file nsis mingw-w64 llvm

# zig 0.14.1: macOS cross-build; also the clang-cl shim backend for xwin
curl -sSL --fail -o zig.tar.xz https://ziglang.org/download/0.14.1/zig-x86_64-linux-0.14.1.tar.xz
tar -xf zig.tar.xz
sudo ln -sf /opt/zig-x86_64-linux-0.14.1/zig /usr/local/bin/zig

# clang-cl shim (required by cargo-xwin: §1.2)
sudo cp scripts/clang-cl-shim.sh /usr/local/bin/clang-cl
sudo chmod +x /usr/local/bin/clang-cl

bash scripts/fetch-models.sh   # ~39 MB, gitignored
```

Optional: `cargo install rustfilt` (demangling crash symbols).

## 1. Windows

### 1.1 MSVC via cargo-xwin

```sh
cd src-tauri
XWIN_ARCH=x86_64 RUSTFLAGS="-C target-feature=+crt-static" \
  cargo xwin build -p tinydict --release --target x86_64-pc-windows-msvc \
  --features embedded-models
cargo tauri bundle -t x86_64-pc-windows-msvc --features embedded-models
```

Output:

- `target/x86_64-pc-windows-msvc/release/bundle/nsis/TinyDict_0.1.0_x64-setup.exe`
- `target/x86_64-pc-windows-msvc/release/tinydict.exe` — standalone: static CRT (`+crt-static`) + static `WebView2LoaderStatic.lib`, no sidecar DLLs. With `--features embedded-models`, models are compiled in. Single exe = complete Windows release.

Notes:

- First `cargo-xwin` run downloads Windows SDK + CRT (cached; internet required).
- `+crt-static`: no dependency on `vcruntime140.dll`.
- No signing on Linux host. SmartScreen warns. Expected.
- `cargo tauri bundle` bundles the already-built exe; it does not run `cargo build`. Run `cargo xwin build` first after code changes.

### 1.2 `clang-cl` shim

Chain: `tauri-build` → `tauri-winres` → `embed-resource` preprocesses the `.rc` file via cc-rs. For `*-pc-windows-msvc` on non-Windows, cc-rs looks for `clang-cl`, which Debian does not package.

- `tauri-winres` also compiles `.rc` with `llvm-rc` on non-Windows hosts. `llvm-rc` must be in PATH (`apt install llvm`).
- `scripts/clang-cl-shim.sh` (installed as `/usr/local/bin/clang-cl`) converts cl flags/triples for `zig cc`:
  - `/imsvc <path>` → dropped (zig ships Windows headers).
  - `--target=x86_64-pc-windows-msvc` → `x86_64-windows-msvc` (zig does not know `pc-`).

### 1.3 Do not use `x86_64-pc-windows-gnu`

Symptom: segfault `0xC0000005` before `main()` — no log, no tray, no canary file. Windows Error Reporting (`.dmp` + Event Viewer): crash in mingw-CRT TLS init (`mov 0xb0(%rax),%rdx` after reading the TLS array from `%gs:0x58`), called from CRT startup.

Cause: Debian default `x86_64-w64-mingw32-gcc` uses the win32 thread model (`/usr/lib/gcc/x86_64-w64-mingw32/12-win32/`). Rust std for `windows-gnu` requires posix/seh threads for correct TLS. `x86_64-w64-mingw32-gcc-posix` crashes identically (verified). Tauri marks `windows-gnu` experimental.

Use MSVC (§1.1). If gnu is required, apply all of:

1. Linker: `RUSTFLAGS="-C linker=x86_64-w64-mingw32-gcc-posix"` (or symlink default gcc to the posix variant). Verify `cargo tauri build` picked it up — check `.text` size.
2. Resources: `llvm-rc` in PATH (`apt install llvm`, symlink).
3. NSIS: `apt install nsis`. Debian 12 NSIS 3.08 lacks `Win/RestartManager.nsh` (required by tauri-bundler ≥2.10):
   ```sh
   curl -sSL -o /usr/share/nsis/Include/Win/RestartManager.nsh \
     https://raw.githubusercontent.com/nsis-dev/nsis/master/Include/Win/RestartManager.nsh
   ```
4. `WebView2Loader.dll`: gnu target imports it dynamically (msvc uses the static lib). Vendored in `src-tauri/webview2/`, listed in `bundle.resources`; installer places it next to the exe.
5. tauri-build bug: for gnu, the `WebView2Loader.dll` copy step uses the old Cargo layout and fails with ENOENT. Workaround: create `target/<triple>/<profile>/build/build/webview2-com-sys/out/x64/` and place `WebView2Loader.dll` there (from crate `webview2-com-sys/<ver>/x64/`) before building.

### 1.4 Windows crash analysis

1. Event Viewer → Application Error: faulting module, offset, exception code.
2. PE timestamp of the binary (`objdump -p exe | grep Time/Date`, unix time). Confirm the crashed exe is the current build.
3. Rebuild the same source with the same profile. `strip = true/false` changes code generation (`.text` differs) — offset mapping requires the same profile. Use `strip = false` for symbols only if offset shift is acceptable.
4. Offset → function: `.pdata` (`RUNTIME_FUNCTION` table) gives function boundaries even in a stripped exe. Then `objdump -d` + call-target analysis (thunks → imports via the PE import directory).
5. Minidump (`.dmp`): streams Exception (6) / ModuleList (4) / ThreadList (3). Exception address − module base = RVA.

## 2. macOS (from Linux)

Tools in repo:

- `scripts/zigcc.sh` — clang→zig wrapper: parses `--target=`/`-arch`/`-mmacosx-version-min` (normalizes version to 2 components), adds `-isystem <zig>/lib/libc/include/any-macos-any` (aarch64 targets otherwise cannot find `objc/*.h`), `-L`/`-F` to `scripts/macos-stubs/`, `-Wl,-undefined,dynamic_lookup` (lld-macho lacks `suppress`; dyld resolves symbols at runtime).
- `scripts/macos-stubs/` — stubs zig lacks: `libiconv.tbd`, `libobjc.tbd`, `frameworks/<Name>.framework/<Name>.tbd` (CoreGraphics, CoreFoundation, Carbon, ApplicationServices, AudioToolbox, CoreAudio, WebKit, CoreVideo, AppKit, Foundation).

```sh
cd src-tauri
export CC_x86_64_apple_darwin=<repo>/scripts/zigcc.sh
export CC_aarch64_apple_darwin=<repo>/scripts/zigcc.sh
export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER=<repo>/scripts/zigcc.sh
export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=<repo>/scripts/zigcc.sh
cargo tauri build --target x86_64-apple-darwin
cargo tauri build --target aarch64-apple-darwin
```

`CC_*` covers C compilation only (cc-rs). Linking requires `CARGO_TARGET_<TRIPLE>_LINKER` — otherwise rustc invokes system `cc` (Debian gcc) and fails on `-framework`/`-arch`.

tauri-bundler cannot create `.app`/`.dmg` on Linux (silently skips). `scripts/make-appbundle.sh` assembles a minimal `.app`:

```sh
bash scripts/make-appbundle.sh target/x86_64-apple-darwin/release/tinydict x86_64 dist/x64tmp
# → dist/x64tmp/TinyDict.app (Info.plist, icon, models in Contents/Resources)
```

Models go to `Contents/Resources` — the path `resource_dir()` finds. `ensure_models` unpacks the gz into the app-data dir on first run.

Limitations:

- `minos` = 11.0 (zig floor), not the declared 10.15.
- No signing/notarization. Gatekeeper blocks until signed or opened via "Open" in properties.

## 3. Linux (native)

```sh
cd src-tauri && cargo tauri build
```

Output: deb, rpm, AppImage, pacman-tar.gz in `target/release/bundle/`. Dependencies: §0.

## 4. Built-in diagnostics

All artifacts include:

- **Canary**: hidden `startup-canary.txt` (Hidden attribute on Windows, `.startup-canary.txt` on macOS/Linux) next to the exe and in the config-dir — written by the first instruction of `main()`. No file → crash before `main()` (loader/CRT).
- **Log**: `<config-dir>/tinydict-YYYY-MM-DD.log` (Windows: `%APPDATA%\dev.tinydict.desktop\`, Linux: `~/.config/...`, macOS: `~/Library/Application Support/...`). Written before any Tauri code. Rotates daily (plus `-N` suffixes past 2 MiB) and only the current day's files are kept — older days are pruned at startup and on rollover. By default only warn/error are written; the `verbose` config flag (Settings → Logging, or `TINYDICT_VERBOSE=1`) raises the level to debug and takes effect immediately.
- **Panic hook**: panics go to the log (GUI app, no console).
- **Fatal dialog**: if `tauri::run` returns an error — MessageBox (Windows) with the error text and the log path.

Key log lines:

```
tinydict: log → ...                       # logger alive
tinydict: startup v... (pid ...)          # main reached
tinydict: config/resources/app_data=...   # paths
tinydict: tray ready                      # tray created
tinydict: ASR models loaded (N threads)
tinydict: trigger installed
tinydict: trigger: HoldStart (state=...)  # trigger events
tinydict: recording: microphone=...       # selected device
tinydict: recording: config ... Hz, ...   # stream config
tinydict: recording: N discontinuity buffers (xrun)   # glitches; recording continues
tinydict: record: output (stop|limit|error), raw_samples=N
tinydict: recording finished: N samples (X.XX c @ 16 kHz)
```

## 5. Fixes made during cross-build

| File | Fix |
|---|---|
| `src-tauri/src/main.rs` | File logger, canary, panic hook, fatal dialog. `TinyDictState` managed **before** `build_menu` (else "state() called before manage()" panic). `sync_autostart` reconciled with real registry state (else `disable()` on a non-existent entry → os error 2). |
| `crates/tinydict-core/src/engine.rs` | `PreparingModels → Idle` transition after model load (else trigger/toggle ignored forever). Toggle for DoubleTap/Combo while Recording (second press = stop). Trigger-event and recording-duration logging. |
| `crates/tinydict-core/src/audio.rs` | `Error::Xrun` (WASAPI discontinuity buffers, e.g. Steam virtual mics) is non-fatal: counted, ignored. Fatal errors returned with real cause, not "too little audio recorded". Recording config and exit-reason logging. |
| `ui/*` | Mic selection: "Default (system)" as separate option + device list + ⟳ refresh + empty state. |
| `src-tauri/tauri.conf.json` | `WebView2Loader.dll` in bundle resources (gnu target; harmless for the static msvc build). |
| `src-tauri/webview2/WebView2Loader.dll` | Vendored x64 loader for the gnu build. |

## 6. New-machine checklist

`bash scripts/build-all.sh` after §0 does all of this: collects artifacts in `dist/`, fetches models if missing.

```sh
# 0. Toolchains (§0), models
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

Post-build check (Windows): run → hidden `startup-canary.txt` next to exe + log in `%APPDATA%\dev.tinydict.desktop\tinydict-YYYY-MM-DD.log` → tray icon → double-press Right Ctrl (or hold, in hold mode) → text in the active field.
