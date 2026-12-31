//! TinyDict — Tauri shell: tray icon + dynamic menu + settings window.
//!
//! All recording/recognition/injection logic lives in tinydict-core::engine (a separate
//! worker thread). The shell only handles: status → tray (icon/tooltip), UI commands,
//! menu (language/mode/autostart/settings/quit).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

use tauri::image::Image;
use tauri::menu::{
    CheckMenuItemBuilder, Menu, MenuBuilder, MenuEvent, MenuItemBuilder, PredefinedMenuItem,
    SubmenuBuilder,
};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, State, Wry, WindowEvent};
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tauri_plugin_autostart::MacosLauncher;

use tinydict_core::audio::MicInfo;
use tinydict_core::config::{Config, Injection, Language, TriggerMode};
use tinydict_core::engine::{self, Engine, EngineState, EngineStatus};

/// Tray icons (embedded — do not depend on where resources are located).
const ICON_IDLE: &[u8] = include_bytes!("../icons/tray-idle.png");
const ICON_LISTENING: &[u8] = include_bytes!("../icons/tray-listening.png");
const ICON_RECORDING: &[u8] = include_bytes!("../icons/tray-recording.png");
const ICON_PROCESSING: &[u8] = include_bytes!("../icons/tray-processing.png");

// ---------------------------------------------------------------------------
// Logging to a file: a GUI app has no console — otherwise every log::error!
// and panic (e.g. "WebView2 runtime not found") is lost without a trace.
// ---------------------------------------------------------------------------

/// Log directory: %APPDATA%/dev.tinydict.desktop (Windows),
/// ~/.config/dev.tinydict.desktop (Linux), ~/Library/Application Support (macOS).
fn log_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }?;
    Some(base.join("dev.tinydict.desktop"))
}

/// Daily rotation: a log file per calendar day (`tinydict-YYYY-MM-DD.log`,
/// plus `-1`, `-2`, … suffixes past [`MAX_LOG_BYTES`]), and only the current
/// day's files are kept — yesterday's logs are deleted, so the log dir does
/// not grow without bound. The active file is re-opened when the day rolls
/// over, so a long-running app never writes into a stale day's file.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct FileLogger {
    state: Mutex<LoggerState>,
}

struct LoggerState {
    file: std::fs::File,
    /// `YYYY-MM-DD` of `file`.
    day: String,
    /// Suffix index of `file` within `day` (0 = no suffix).
    seq: u32,
    /// Bytes written to `file` since it was opened.
    bytes: u64,
}

impl Log for FileLogger {
    fn enabled(&self, _metadata: &Metadata) -> bool {
        true
    }
    fn log(&self, record: &Record) {
        let now = SystemTime::now();
        let ts = now
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let line = format!(
            "[{ts}] {:<5} {}: {}\n",
            record.level(),
            record.target(),
            record.args()
        );
        let Ok(mut state) = self.state.lock() else { return };
        // Roll over at midnight, or when the day's file hits the size cap.
        let today = today_string(now);
        if state.day != today || state.bytes > MAX_LOG_BYTES {
            let seq = if state.day != today { 0 } else { state.seq + 1 };
            if let Some(dir) = log_dir() {
                if let Ok((file, day, seq)) = open_log_file(&dir, &today, seq) {
                    state.file = file;
                    state.day = day;
                    state.seq = seq;
                    state.bytes = 0;
                }
            }
        }
        let _ = state.file.write_all(line.as_bytes());
        state.bytes = state.bytes.saturating_add(line.len() as u64);
    }
    fn flush(&self) {
        if let Ok(mut state) = self.state.lock() {
            let _ = state.file.flush();
        }
    }
}

/// Calendar date (`YYYY-MM-DD`, local time) of `now`, from the epoch alone —
/// no date crate: civil-from-days (Howard Hinnant's algorithm).
fn today_string(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // UTC: no date crate in the tree, and a 24 h boundary in UTC is
    // plenty for rotation/pruning.
    let days = secs.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn log_file_name(day: &str, seq: u32) -> String {
    if seq == 0 {
        format!("tinydict-{day}.log")
    } else {
        format!("tinydict-{day}-{seq}.log")
    }
}

/// Opens (appending to) the log file for `day` at `seq`, pruning older
/// days first. Returns the file, its day and its suffix index.
fn open_log_file(dir: &PathBuf, day: &str, seq: u32) -> std::io::Result<(std::fs::File, String, u32)> {
    prune_old_logs(dir, day);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(log_file_name(day, seq)))?;
    Ok((file, day.to_string(), seq))
}

/// Deletes every `tinydict-*.log` from a day before `today` (and the legacy
/// single `tinydict.log`), so only today's logs survive a restart.
fn prune_old_logs(dir: &PathBuf, today: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == "tinydict.log" {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        let Some(rest) = name.strip_prefix("tinydict-") else { continue };
        let Some(rest) = rest.strip_suffix(".log") else { continue };
        // Date part is the first 10 chars (`YYYY-MM-DD`); a `-N` size
        // suffix may follow. String comparison works for ISO dates.
        let date = &rest[..rest.len().min(10)];
        if date.len() == 10 && date < today {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Level for `verbose`: info/debug diagnostics; otherwise warn/error only.
/// `TINYDICT_VERBOSE=1` overrides the config (for debugging without the UI).
fn verbose_enabled() -> bool {
    if let Ok(v) = std::env::var("TINYDICT_VERBOSE") {
        return matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    log_dir()
        .and_then(|d| Config::load(&d.join("config.json")).ok())
        .map(|c| c.verbose)
        .unwrap_or(false)
}

fn init_logger() {
    let Some(dir) = log_dir() else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let today = today_string(SystemTime::now());
    let Ok((file, day, seq)) = open_log_file(&dir, &today, 0) else {
        return;
    };
    let _ = log::set_logger(Box::leak(Box::new(FileLogger {
        state: Mutex::new(LoggerState {
            file,
            day,
            seq,
            bytes: 0,
        }),
    })));
    apply_log_level(verbose_enabled());
    log::info!("tinydict: log → {}", log_path_display());
}

/// Applies the current `verbose` setting to the global log level. Called
/// from `apply_config`, so toggling the UI checkbox takes effect at once,
/// without a restart.
fn apply_log_level(verbose: bool) {
    log::set_max_level(if verbose { LevelFilter::Debug } else { LevelFilter::Warn });
}

/// Writes a startup marker to the log dir and next to the exe — before the logger is initialized.
/// Hidden: a dotfile on Unix (Finder / `ls` hide it), the Hidden attribute on Windows.
fn canary() {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = log_dir() {
        dirs.push(d);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(p) = exe.parent() {
            dirs.push(p.to_path_buf());
        }
    }
    for dir in dirs {
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(canary_file_name());
        let _ = std::fs::write(&path, format!("started at {ts}\n"));
        hide_canary(&path);
        // Drop the pre-hidden name, if a previous version left one.
        if canary_file_name() != "startup-canary.txt" {
            let _ = std::fs::remove_file(dir.join("startup-canary.txt"));
        }
    }
}

#[cfg(windows)]
fn canary_file_name() -> &'static str {
    "startup-canary.txt"
}
#[cfg(not(windows))]
fn canary_file_name() -> &'static str {
    ".startup-canary.txt"
}

/// Marks the canary file hidden on Windows (no-op elsewhere: the dotfile
/// name already hides it). Best effort — the marker matters, not the flag.
#[cfg(windows)]
fn hide_canary(path: &std::path::Path) {
    unsafe extern "system" {
        fn SetFileAttributesW(lpFileName: *const u16, dwFileAttributes: u32) -> i32;
    }
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x02;
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN);
    }
}
#[cfg(not(windows))]
fn hide_canary(_path: &std::path::Path) {}

/// Modal dialog with the startup error (Windows): a silent exit without a dialog is
/// the worst scenario for diagnostics.
#[cfg(windows)]
fn show_fatal_dialog(msg: &str) {
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            kind: u32,
        ) -> i32;
    }
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let text = wide(msg);
    let caption = wide("TinyDict");
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x10);
    }
}

#[cfg(not(windows))]
fn show_fatal_dialog(msg: &str) {
    eprintln!("tinydict: {msg}");
}

/// Shared application state (managed state).
struct TinyDictState {
    engine: Engine,
    config_path: PathBuf,
    /// Last engine status (for the get_status command).
    last_status: Mutex<Option<EngineStatus>>,
}

fn main() {
    // Canary: the very first write to disk. If this file is missing — the crash
    // happened before/at the very start of main (loader, CRT, FFI initialization).
    canary();
    init_logger();
    // Panics (including from tauri threads) — to the log, not into the void.
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "?".into());
        let msg = info
            .payload_as_str()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "<no panic message>".into());
        log::error!("tinydict: panic at {loc}: {msg}");
        eprintln!("tinydict: panic at {loc}: {msg}");
    }));

    log::info!(
        "tinydict: starting v{} (pid {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );

    let res = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .setup(setup)
        .on_window_event(|window, event| {
            // Closing the settings window — only hide it; the app lives in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            set_config,
            list_mics,
            get_status,
            toggle,
            toggle_listening
        ])
        .build(tauri::generate_context!())
        .map(|app| {
            // LSUIElement: no Dock icon, so no RunEvent::Reopen — a vanished
            // NSStatusItem (#12060) is recovered by `update_tray` on a
            // failed apply, and the settings window can exit Listening.
            app.run(|_, _| {});
        });

    if let Err(e) = res {
        let msg = format!("tinydict: startup failed: {e}\n\nLog: {}", log_path_display());
        log::error!("{msg}");
        show_fatal_dialog(&msg);
        std::process::exit(1);
    }
}

fn log_path_display() -> String {
    log_dir()
        .map(|d| {
            d.join(log_file_name(&today_string(SystemTime::now()), 0))
                .display()
                .to_string()
        })
        .unwrap_or_else(|| "(not found)".into())
}

fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = app.path().app_config_dir()?.join("config.json");
    let resource_dir = app.path().resource_dir()?;
    let app_data_dir = app.path().app_data_dir()?;
    log::info!(
        "tinydict: config={}", config_path.display()
    );
    log::info!("tinydict: resources={}", resource_dir.display());
    log::info!("tinydict: app_data={}", app_data_dir.display());

    // Engine + status channel. State must be registered before
    // build_menu: the menu reads the config via app.state::<TinyDictState>().
    let (status_tx, status_rx) = mpsc::channel::<EngineStatus>();
    // Injection must run on the main thread: on macOS enigo's TIS calls
    // assert the main queue and trap (SIGTRAP) when called from the
    // engine thread. Dispatch to the main thread and wait for the result.
    let main_handle = app.handle().clone();
    let main_handle_delete = main_handle.clone();
    let engine = engine::spawn(
        engine::EngineOpts {
            config_path: config_path.clone(),
            resource_dir,
            app_data_dir,
            inject: Some(std::sync::Arc::new(move |text: String, method: Injection| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                let handle = main_handle.clone();
                if let Err(e) = handle.run_on_main_thread(move || {
                    let _ = tx.send(tinydict_core::inject::inject(&text, method));
                }) {
                    return Err(format!("dispatch injection to main thread: {e}"));
                }
                match rx.recv() {
                    Ok(res) => res,
                    Err(_) => Err("main thread dropped injection result".to_string()),
                }
            })),
            // Word deletion uses the same main-thread dispatch: enigo key
            // sends trap on the engine thread on macOS.
            delete_words: Some(std::sync::Arc::new(move |count: usize, combo: tinydict_core::trigger::Combo| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                let handle = main_handle_delete.clone();
                if let Err(e) = handle.run_on_main_thread(move || {
                    let _ = tx.send(tinydict_core::inject::delete_words(count, &combo));
                }) {
                    return Err(format!("dispatch delete-words to main thread: {e}"));
                }
                match rx.recv() {
                    Ok(res) => res,
                    Err(_) => Err("main thread dropped delete-words result".to_string()),
                }
            })),
        },
        status_tx,
    );
    app.manage(TinyDictState {
        engine,
        config_path,
        last_status: Mutex::new(None),
    });

    // Tray: icon + menu + events.
    //
    // `icon_as_template(false)` is explicit: the state icons differ only by
    // colour (idle grey, listening blue, recording red, processing orange).
    // As a template macOS renders them as a monochrome silhouette, so every
    // state would look identical — and the user would have no indication
    // that recording is running. A stable `with_id` also helps macOS keep
    // the menu-bar item across relaunch.
    let menu = build_menu(&app.handle())?;
    let tray = TrayIconBuilder::with_id("tinydict-tray")
        .icon(Image::from_bytes(ICON_IDLE)?)
        .icon_as_template(false)
        .tooltip("TinyDict")
        .menu(&menu)
        .on_menu_event(handle_menu_event)
        .build(app)?;
    app.manage(tray.clone());
    app.manage(TrayApplied::default());
    log::info!("tinydict: tray ready");

    let app_handle = app.handle().clone();
    std::thread::Builder::new()
        .name("tinydict-status".into())
        .spawn(move || status_thread(app_handle, status_rx))
        .expect("spawn status thread");
    Ok(())
}

// ---------------------------------------------------------------------------
// Tray menu
// ---------------------------------------------------------------------------

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let cfg = load_config(app);

    let lang_item = |id: &str, text: &str, checked: bool| {
        CheckMenuItemBuilder::new(text).id(id).checked(checked).build(app)
    };
    let lang_auto = lang_item("lang:auto", "Auto (detection)", cfg.language == Language::Auto)?;
    let lang_en = lang_item("lang:en", "English", cfg.language == Language::En)?;
    let lang_ru = lang_item("lang:ru", "Russian", cfg.language == Language::Ru)?;
    let lang_uk = lang_item("lang:uk", "Ukrainian", cfg.language == Language::Uk)?;
    let lang_menu = SubmenuBuilder::new(app, "Language")
        .items(&[&lang_auto, &lang_en, &lang_ru, &lang_uk])
        .build()?;

    let mode_dt = CheckMenuItemBuilder::new("Double tap")
        .id("mode:doubletap")
        .checked(cfg.trigger.mode == TriggerMode::Doubletap)
        .build(app)?;
    let mode_hold = CheckMenuItemBuilder::new("Hold")
        .id("mode:hold")
        .checked(cfg.trigger.mode == TriggerMode::Hold)
        .build(app)?;
    let mode_combo = CheckMenuItemBuilder::new("Key combination")
        .id("mode:combo")
        .checked(cfg.trigger.mode == TriggerMode::Combo)
        .build(app)?;
    let mode_menu = SubmenuBuilder::new(app, "Trigger mode")
        .items(&[&mode_dt, &mode_hold, &mode_combo])
        .build()?;

    let settings = MenuItemBuilder::new("Settings…").id("settings").build(app)?;
    let listen = MenuItemBuilder::new("Listen by voice (wake word)")
        .id("listen")
        .build(app)?;
    let autostart = CheckMenuItemBuilder::new("Launch at system startup")
        .id("autostart")
        .checked(cfg.autostart)
        .build(app)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit = PredefinedMenuItem::quit(app, Some("Quit"))?;

    MenuBuilder::new(app)
        .items(&[
            &lang_menu,
            &mode_menu,
            &sep1,
            &listen,
            &settings,
            &autostart,
            &sep2,
            &quit,
        ])
        .build()
}

fn handle_menu_event(app: &AppHandle, event: MenuEvent) {
    let id = event.id();
    if id == "settings" {
        if let Some(w) = app.get_webview_window("settings") {
            let _ = w.show();
            let _ = w.set_focus();
        }
        return;
    }
    if id == "listen" {
        app.state::<TinyDictState>().engine.toggle_listening();
        return;
    }
    if id == "autostart" {
        let mut cfg = load_config(app);
        cfg.autostart = !cfg.autostart;
        apply_config(app, cfg);
        return;
    }
    let s = id.as_ref();
    if let Some(lang) = s.strip_prefix("lang:") {
        let language = match lang {
            "auto" => Language::Auto,
            "en" => Language::En,
            "ru" => Language::Ru,
            "uk" => Language::Uk,
            _ => return,
        };
        let mut cfg = load_config(app);
        cfg.language = language;
        apply_config(app, cfg);
        return;
    }
    if let Some(mode) = s.strip_prefix("mode:") {
        let mode = match mode {
            "doubletap" => TriggerMode::Doubletap,
            "hold" => TriggerMode::Hold,
            "combo" => TriggerMode::Combo,
            _ => return,
        };
        let mut cfg = load_config(app);
        cfg.trigger.mode = mode;
        apply_config(app, cfg);
    }
}

/// Saves the config, syncs autostart, reloads the engine and the tray menu.
fn apply_config(app: &AppHandle, cfg: Config) {
    let path = app.state::<TinyDictState>().config_path.clone();
    if let Err(e) = cfg.save(&path) {
        log::error!("tinydict: saving config: {e}");
        return;
    }
    apply_log_level(cfg.verbose);
    log::info!("tinydict: verbose logging {}", if cfg.verbose { "on" } else { "off" });
    sync_autostart(app, cfg.autostart);
    app.state::<TinyDictState>().engine.reload_config();
    // Both entry points (tray menu and settings window) go through here,
    // so the other side can re-read the file instead of showing stale values.
    let _ = app.emit("config-changed", ());
    if let Ok(menu) = build_menu(app) {
        let tray = app.state::<TrayIcon<Wry>>();
        if let Err(e) = tray.set_menu(Some(menu)) {
            log::error!("tinydict: tray set_menu: {e}");
        }
    }
}

fn sync_autostart(app: &AppHandle, enabled: bool) {
    let mgr = app.autolaunch();
    // Sync against the actual registry state: disable() on a non-existent
    // entry returns ERROR_FILE_NOT_FOUND (os error 2) — that is not an error.
    let current = mgr.is_enabled().unwrap_or(false);
    if enabled == current {
        return;
    }
    let res = if enabled { mgr.enable() } else { mgr.disable() };
    if let Err(e) = res {
        log::warn!("tinydict: autostart: {e}");
    }
}

fn load_config(app: &AppHandle) -> Config {
    let path = app.state::<TinyDictState>().config_path.clone();
    Config::load(&path).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Engine status → tray + events for the UI
// ---------------------------------------------------------------------------

fn status_thread(app: AppHandle, rx: mpsc::Receiver<EngineStatus>) {
    while let Ok(st) = rx.recv() {
        {
            let state = app.state::<TinyDictState>();
            if let Ok(mut guard) = state.last_status.lock() {
                *guard = Some(st.clone());
            }
        }
        let _ = app.emit("engine-status", &st);
        let app2 = app.clone();
        let st2 = st.clone();
        let _ = app.run_on_main_thread(move || update_tray(&app2, &st2));
    }
}

/// Last (state, last_error) actually pushed to the native tray.
///
/// Frequent `set_icon`/`set_tooltip` calls are what trigger the known
/// Tauri/macOS bug (tauri-apps/tauri#12060): the `NSStatusItem` silently
/// vanishes from the menu bar, with no error surfaced, leaving the app
/// with no indication at all. The engine re-sends the same state on
/// errors, so only touch the native tray when something really changed.
#[derive(Default)]
struct TrayApplied(Mutex<Option<(EngineState, Option<String>)>>);

/// Pushes `st` to the native tray (icon + tooltip). The template flag
/// is set once at build time (`.icon_as_template(false)`), so plain
/// `set_icon` is enough — the deprecated atomic variant is what the
/// known macOS vanishing bug (#12060) is most often reported against.
fn apply_tray(app: &AppHandle, st: &EngineStatus) -> Result<(), tauri::Error> {
    let Some(tray) = app.try_state::<TrayIcon<Wry>>() else {
        return Ok(());
    };
    let (icon, mut tip) = match st.state {
        EngineState::Idle => (ICON_IDLE, "TinyDict — ready".to_string()),
        EngineState::Listening => (
            ICON_LISTENING,
            "TinyDict — listening for the wake word…".to_string(),
        ),
        EngineState::PreparingModels => (
            ICON_PROCESSING,
            "TinyDict — unpacking models…".to_string(),
        ),
        EngineState::Recording => (ICON_RECORDING, "TinyDict — recording…".to_string()),
        EngineState::Processing => (ICON_PROCESSING, "TinyDict — recognizing…".to_string()),
        EngineState::Injecting => (ICON_PROCESSING, "TinyDict — injecting text…".to_string()),
    };
    if let Some(e) = &st.last_error {
        tip.push_str(&format!("  ⚠ {e}"));
    }
    if let Ok(img) = Image::from_bytes(icon) {
        tray.set_icon(Some(img))?;
    }
    tray.set_tooltip(Some(tip))
}

/// Recreate the NSStatusItem and re-apply the last known state.
/// Recovery for #12060: the item vanishes silently (no error), most
/// often while the wake-word listener holds the microphone, leaving
/// the app with no way to exit Listening. Called on Dock Reopen and
/// when an apply fails.
fn recreate_tray(app: &AppHandle) {
    let Some(tray) = app.try_state::<TrayIcon<Wry>>() else {
        return;
    };
    if let Err(e) = tray.set_visible(false).and_then(|_| tray.set_visible(true)) {
        log::warn!("tinydict: tray recreate: {e}");
        return;
    }
    let last = app
        .state::<TinyDictState>()
        .last_status
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if let Some(st) = last {
        if let Err(e) = apply_tray(app, &st) {
            log::warn!("tinydict: tray update after recreate: {e}");
        }
    }
}

fn update_tray(app: &AppHandle, st: &EngineStatus) {
    let key = (st.state, st.last_error.clone());
    {
        let applied = app.state::<TrayApplied>();
        if let Ok(mut guard) = applied.0.lock() {
            if guard.as_ref() == Some(&key) {
                return; // already displayed — do not poke the native tray
            }
            *guard = Some(key);
        }
    }
    if let Err(e) = apply_tray(app, st) {
        log::warn!("tinydict: tray update: {e} — recreating the tray icon");
        recreate_tray(app);
    }
}

// ---------------------------------------------------------------------------
// Commands for the UI
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_config(state: State<'_, TinyDictState>) -> Config {
    Config::load(&state.config_path).unwrap_or_default()
}

#[tauri::command]
fn set_config(app: AppHandle, config: Config) -> Result<(), String> {
    let mut cfg = config;
    cfg.validate();
    apply_config(&app, cfg);
    Ok(())
}

#[tauri::command]
fn list_mics() -> Vec<MicInfo> {
    tinydict_core::audio::list_input_mics()
}

#[tauri::command]
fn get_status(state: State<'_, TinyDictState>) -> Option<EngineStatus> {
    state.last_status.lock().ok().and_then(|g| g.clone())
}

#[tauri::command]
fn toggle(state: State<'_, TinyDictState>) {
    state.engine.toggle();
}

/// Exit/enter Listening from the settings window too: the tray menu
/// is the only other entry point, and the tray icon can vanish (#12060)
/// exactly while Listening is active.
#[tauri::command]
fn toggle_listening(state: State<'_, TinyDictState>) {
    state.engine.toggle_listening();
}