//! TinyDict state machine: Idle → Recording → Processing → Injecting → Idle.
//!
//! A single worker thread owns all the logic; blocking operations (recording,
//! ASR) are offloaded to child threads, and the worker stays responsive to
//! commands (hold-end, cancel, reload config, quit). Trigger events arrive
//! from the hook callback through the same channel.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, atomic::AtomicBool};
use std::sync::atomic::Ordering;

use crate::asr::AsrEngine;
use crate::audio;
use crate::bundle::{self, ModelPaths};
use crate::config::{Config, Injection};
use crate::inject::{delete_words, inject};
use crate::trigger::{Combo, Trigger, TriggerBinding, TriggerEvent};
use crate::wakeword::{self, ListenerEvent};

/// Current engine state (for the tray icon / tooltip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum EngineState {
    Idle,
    /// Unpacking/loading models (first run).
    PreparingModels,
    /// Wake-word mode: listening continuously for the activation phrase.
    Listening,
    Recording,
    Processing,
    Injecting,
}

/// Status for the UI (tray tooltip, icon).
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineStatus {
    pub state: EngineState,
    /// Last error (for display in settings); cleared by a new success.
    pub last_error: Option<String>,
    /// Last recognized string (for debugging/About).
    pub last_transcript: Option<String>,
}

/// Commands from the UI / tests.
#[derive(Debug, Clone)]
pub enum EngineCmd {
    /// Manual start/stop (tray icon, harness).
    Toggle,
    /// Stop recording (hold-end equivalent).
    Stop,
    /// Cancel everything; in Processing — do not inject the result.
    Cancel,
    /// Hot reload of the config (the file changed).
    ReloadConfig,
    /// Toggle wake-word ("listening") mode on/off.
    ToggleListening,
    /// Shut down the engine.
    Quit,
}

/// Messages to the worker thread.
enum EngineMsg {
    Trigger(TriggerEvent),
    RecordDone(Result<(Vec<f32>, u32), String>),
    AsrDone(Result<String, String>),
    Listener(ListenerEvent),
    Cmd(EngineCmd),
}

/// Engine launch parameters.
pub struct EngineOpts {
    /// Path to config.json.
    pub config_path: PathBuf,
    /// Resource directory (gz models in the installer).
    pub resource_dir: PathBuf,
    /// App-data dir (unpacked models, default config).
    pub app_data_dir: PathBuf,
    /// Text injection, if the host needs it on a specific thread.
    ///
    /// On macOS enigo's `text()`/`key()` call TIS input-source APIs that
    /// `dispatch_assert_queue` to the main thread — calling them from the
    /// engine thread traps (SIGTRAP, `dispatch_assert_queue_fail`) on the
    /// first injection. The Tauri host therefore supplies a closure that
    /// dispatches to the main thread and waits for the result. `None` →
    /// inject directly on the engine thread (harness / non-macOS).
    pub inject: Option<std::sync::Arc<dyn Fn(String, Injection) -> Result<(), String> + Send + Sync>>,
    /// Word deletion ("delete m words"), if the host needs it on a specific
    /// thread. Same main-thread reason as [`EngineOpts::inject`]: on macOS
    /// enigo key sends from the engine thread trap. `None` → delete directly
    /// on the engine thread (harness / non-macOS).
    pub delete_words: Option<std::sync::Arc<dyn Fn(usize, Combo) -> Result<(), String> + Send + Sync>>,
}

/// Engine handle: sends commands; stops on drop.
pub struct Engine {
    cmd_tx: Sender<EngineCmd>,
}

impl Engine {
    pub fn toggle(&self) {
        let _ = self.cmd_tx.send(EngineCmd::Toggle);
    }
    pub fn stop(&self) {
        let _ = self.cmd_tx.send(EngineCmd::Stop);
    }
    pub fn cancel(&self) {
        let _ = self.cmd_tx.send(EngineCmd::Cancel);
    }
    pub fn reload_config(&self) {
        let _ = self.cmd_tx.send(EngineCmd::ReloadConfig);
    }
    pub fn toggle_listening(&self) {
        let _ = self.cmd_tx.send(EngineCmd::ToggleListening);
    }
    pub fn quit(&self) {
        let _ = self.cmd_tx.send(EngineCmd::Quit);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.quit();
    }
}

/// Starts the engine in a background thread. Status goes to `status_tx`.
pub fn spawn(opts: EngineOpts, status_tx: Sender<EngineStatus>) -> Engine {
    let (cmd_tx, cmd_rx) = channel::<EngineCmd>();
    std::thread::Builder::new()
        .name("tinydict-engine".into())
        .spawn(move || worker(opts, cmd_rx, status_tx))
        .expect("spawn engine thread");
    Engine { cmd_tx }
}

struct Worker {
    cfg: Config,
    models: Option<ModelPaths>,
    asr: Option<Arc<AsrEngine>>,
    /// Unpacked espeak-ng data dir (phonetic matching); None → phonetic off.
    espeak_data: Option<PathBuf>,
    state: EngineState,
    last_error: Option<String>,
    last_transcript: Option<String>,
    /// Trigger (kept until reload/quit).
    trigger: Option<Trigger>,
    /// Wake-word listener (Listening state; None otherwise).
    listener: Option<wakeword::Listener>,
    /// Stop-by-voice monitor (alive while recording with stopByVoice).
    stop_monitor: Option<wakeword::StopMonitor>,
    /// Stop flag for the current recording (hold-end / stop / cancel / limit).
    record_stop: Option<Arc<AtomicBool>>,
    /// Recording was started from the Listening state (wake word or a hotkey
    /// pressed during listening) → resume listening when its flow finishes,
    /// instead of dropping back to Idle.
    resume_listening: bool,
    /// Current recording carries a wake-word pre-roll (its transcript starts with
    /// the activation phrase) → strip that phrase before injection.
    strip_leading_wake: bool,
    /// The current recording runs a stop-by-voice monitor (config
    /// `stopByVoice`, or any wake-word recording — see `start_recording`):
    /// its transcript may end with the stop phrase → strip it.
    stop_by_voice_active: bool,
    /// Channel for worker messages (all components send here).
    msg_tx: Sender<EngineMsg>,
    status_tx: Sender<EngineStatus>,
    opts: EngineOpts,
}

fn worker(opts: EngineOpts, cmd_rx: Receiver<EngineCmd>, status_tx: Sender<EngineStatus>) {
    let (msg_tx, msg_rx) = channel::<EngineMsg>();
    let mut w = Worker {
        cfg: Config::default(),
        models: None,
        asr: None,
        espeak_data: None,
        state: EngineState::PreparingModels,
        last_error: None,
        last_transcript: None,
        trigger: None,
        listener: None,
        stop_monitor: None,
        record_stop: None,
        resume_listening: false,
        strip_leading_wake: false,
        stop_by_voice_active: false,
        msg_tx: msg_tx.clone(),
        status_tx: status_tx.clone(),
        opts,
    };

    w.set_state(EngineState::PreparingModels);
    w.load_config_and_models();
    // Ask for every macOS permission (Accessibility, Input Monitoring,
    // Microphone) now, before the trigger is installed — not on first
    // hotkey/recording. No-op on other platforms.
    let mic = if w.cfg.mic_device.trim().is_empty() {
        None
    } else {
        Some(w.cfg.mic_device.as_str())
    };
    crate::permissions::request_all_at_startup(mic);
    w.install_trigger();
    // Models are loaded (the error — in last_error): switch to Idle. Otherwise
    // the PreparingModels state is forever, and the trigger/toggle are ignored.
    w.set_state(EngineState::Idle);

    loop {
        let msg = match recv_merged(&msg_rx, &cmd_rx) {
            Some(m) => m,
            None => break, // quit / all channels closed
        };
        match msg {
            EngineMsg::Cmd(EngineCmd::Quit) => break,
            EngineMsg::Cmd(EngineCmd::Toggle) => w.on_toggle(),
            EngineMsg::Cmd(EngineCmd::Stop) => w.on_stop(),
            EngineMsg::Cmd(EngineCmd::Cancel) => w.on_cancel(),
            EngineMsg::Cmd(EngineCmd::ReloadConfig) => {
                w.load_config_and_models();
                w.install_trigger();
                w.restart_listener_if_active();
            }
            EngineMsg::Cmd(EngineCmd::ToggleListening) => w.on_toggle_listening(),
            EngineMsg::Trigger(ev) => w.on_trigger(ev),
            EngineMsg::RecordDone(res) => w.on_record_done(res),
            EngineMsg::AsrDone(res) => w.on_asr_done(res),
            EngineMsg::Listener(ev) => w.on_listener_event(ev),
        }
    }

    w.listener = None; // drop → stop + join
    w.stop_monitor = None;
    w.trigger = None; // drop → request_stop
    w.stop_recording();
    w.set_state(EngineState::Idle);
}

impl Worker {
    fn set_state(&mut self, state: EngineState) {
        self.state = state;
        let _ = self.status_tx.send(EngineStatus {
            state,
            last_error: self.last_error.clone(),
            last_transcript: self.last_transcript.clone(),
        });
    }

    fn load_config_and_models(&mut self) {
        match Config::load(&self.opts.config_path) {
            Ok(cfg) => self.cfg = cfg,
            Err(e) => {
                self.last_error = Some(format!("config: {e} (using default)"));
                self.cfg = Config::default();
            }
        }
        if self.asr.is_some() {
            return; // models are already loaded
        }
        match bundle::ensure_models(&self.opts.resource_dir, &self.opts.app_data_dir) {
            Ok(paths) => {
                let threads = AsrEngine::recommended_threads();
                match AsrEngine::load(&paths, threads) {
                    Ok(asr) => {
                        log::info!("tinydict: ASR models loaded ({threads} threads)");
                        self.models = Some(paths);
                        self.asr = Some(Arc::new(asr));
                    }
                    Err(e) => {
                        self.last_error = Some(format!("models: {e}"));
                        log::error!("tinydict: {e}");
                    }
                }
            }
            Err(e) => {
                self.last_error = Some(format!("models unpack: {e}"));
                log::error!("tinydict: {e}");
            }
        }
        // espeak-ng data (phonetic wake-word matching): optional — a missing
        // resource only turns the phonetic layer off.
        match bundle::ensure_espeak_data(&self.opts.resource_dir, &self.opts.app_data_dir) {
            Ok(dir) => self.espeak_data = Some(dir),
            Err(e) => {
                log::warn!("tinydict: espeak data unavailable ({e}) — phonetic matching off");
            }
        }
    }

    /// Listener/monitor session languages: the config override, otherwise
    /// estimated from the phrase's script (see [`wakeword::estimate_langs`]).
    fn listener_langs_for(&self, phrase: &str) -> Vec<String> {
        let model_langs: Vec<String> = self
            .asr
            .as_ref()
            .map(|a| a.languages())
            .unwrap_or_else(|| vec!["en".to_string()]);
        // Drop user-disabled languages (CPU optimisation); never end up with an
        // empty set — if everything is disabled, fall back to all model languages.
        let disabled = &self.cfg.wake_word.disabled_langs;
        let all: Vec<String> = {
            let filtered: Vec<String> = model_langs
                .iter()
                .filter(|l| !disabled.iter().any(|d| d == *l))
                .cloned()
                .collect();
            if filtered.is_empty() {
                model_langs
            } else {
                filtered
            }
        };
        let override_lang = self.cfg.wake_word.lang.trim();
        if !override_lang.is_empty() {
            let lang = override_lang.to_string();
            if all.is_empty() || all.iter().any(|l| *l == lang) {
                return vec![lang];
            }
        }
        wakeword::estimate_langs(phrase, &all)
    }

    /// Listening-session languages: union of the wake phrase estimate and
    /// the delete-words template estimate. A wake phrase in one script and a
    /// template in another (e.g. wake "hey dict", template "удали {n} слов")
    /// must both be recognized, so the session covers both scripts. This is
    /// the main CPU cost of the delete feature when scripts differ: each
    /// extra language is one more decode pass (measured in the devlog
    /// load test, scenario C).
    fn listening_langs(&self) -> Vec<String> {
        let mut langs = self.listener_langs_for(&self.cfg.wake_word.phrase);
        if self.cfg.delete_words.enabled {
            let template = self.cfg.delete_words.template.replace("{n}", " ");
            for l in self.listener_langs_for(&template) {
                if !langs.iter().any(|x| *x == l) {
                    langs.push(l);
                }
            }
        }
        langs
    }

    fn on_toggle_listening(&mut self) {
        match self.state {
            EngineState::Listening => {
                self.stop_listener();
                self.resume_listening = false; // user turned listening off explicitly
                self.set_state(EngineState::Idle);
                log::info!("tinydict: listening mode off");
            }
            EngineState::Idle => self.start_listening(),
            // Recording/Processing/Injecting/PreparingModels — ignore.
            _ => {}
        }
    }

    /// Start the wake-word listener (Idle → Listening). On a precondition
    /// failure (no models / no phrase) it reports the error and stays/goes Idle.
    fn start_listening(&mut self) {
        if self.asr.is_none() {
            self.last_error = Some("models not loaded — listening unavailable".into());
            self.set_state(EngineState::Idle);
            return;
        }
        let phrase = self.cfg.wake_word.phrase.trim().to_string();
        if phrase.is_empty() {
            self.last_error = Some("wake phrase not set — open Settings and set it".into());
            self.set_state(EngineState::Idle);
            return;
        }
        let Some(asr) = self.asr.clone() else {
            self.set_state(EngineState::Idle);
            return;
        };
        // Delete-words template: validated here so a bad template only
        // disables the command (the listener still starts for the wake word).
        let delete_template = if self.cfg.delete_words.enabled {
            match wakeword::DeleteTemplate::from_template(&self.cfg.delete_words.template) {
                Ok(_) => Some(self.cfg.delete_words.template.clone()),
                Err(e) => {
                    log::warn!("tinydict: delete-words disabled: {e}");
                    None
                }
            }
        } else {
            None
        };
        let opts = wakeword::ListenerOpts {
            device: if self.cfg.mic_device.trim().is_empty() {
                None
            } else {
                Some(self.cfg.mic_device.clone())
            },
            langs: self.listening_langs(),
            phrase,
            phonetic: self.cfg.wake_word.phonetic && self.espeak_data.is_some(),
            espeak_data_dir: self.espeak_data.clone().unwrap_or_else(std::env::temp_dir),
            delete_template,
            delete_max_words: self.cfg.delete_words.max_words,
        };
        let tx = self.msg_tx.clone();
        self.listener = Some(wakeword::Listener::spawn(asr, opts, move |ev| {
            let _ = tx.send(EngineMsg::Listener(ev));
        }));
        self.set_state(EngineState::Listening);
        log::info!("tinydict: listening mode on");
    }

    /// End of a recording flow (transcribed/errored/cancelled): go back to
    /// Listening if the recording had been started from Listening, else Idle.
    fn end_record_flow(&mut self) {
        let resume = std::mem::take(&mut self.resume_listening);
        if resume {
            self.start_listening();
        } else {
            self.set_state(EngineState::Idle);
        }
    }

    /// Clean the transcript before injection:
    /// - a wake-word recording carries a pre-roll whose transcript starts with the
    ///   activation phrase → strip it (the phrase is the command, not content);
    /// - a recording ended by the stop word carries that word at the end → strip
    ///   it (only when stop-by-voice is enabled and a stop phrase is set).
    fn transcript_for_injection(&self, text: &str) -> String {
        let mut text = text.to_string();
        if self.strip_leading_wake {
            text = wakeword::strip_leading_phrase(&text, &self.cfg.wake_word.phrase);
        }
        if self.stop_by_voice_active {
            let stop = self.cfg.wake_word.effective_stop_phrase();
            if !stop.trim().is_empty() {
                text = wakeword::strip_trailing_phrase(&text, &stop);
            }
        }
        text
    }

    /// Delete `count` words with the configured combination, falling back
    /// to `fallbackCombo` only when sending the primary one fails.
    fn do_delete_words(&mut self, count: usize) -> Result<(), String> {
        let combo = self
            .cfg
            .delete_words
            .combo()
            .map_err(|e| format!("delete-words combo: {e}"))?;
        let run = |combo: &Combo| -> Result<(), String> {
            match &self.opts.delete_words {
                Some(f) => f(count, *combo),
                None => delete_words(count, combo),
            }
        };
        match run(&combo) {
            Ok(()) => Ok(()),
            Err(e) => {
                if let Some(fallback) = self.cfg.delete_words.fallback_combo() {
                    log::warn!("tinydict: delete-words primary combo failed ({e}); trying fallback");
                    run(&fallback)
                } else {
                    Err(e)
                }
            }
        }
    }

    fn stop_listener(&mut self) {
        if let Some(mut l) = self.listener.take() {
            l.stop();
        }
    }

    /// Config reload while listening: restart the listener with the new phrase.
    fn restart_listener_if_active(&mut self) {
        if self.state == EngineState::Listening {
            self.stop_listener();
            self.set_state(EngineState::Idle);
            self.on_toggle_listening(); // Idle → Listening with the new config
        }
    }

    fn on_listener_event(&mut self, ev: ListenerEvent) {
        match ev {
            ListenerEvent::Wake { preroll, rate } => {
                if self.state != EngineState::Listening {
                    return; // toggled off meanwhile
                }
                log::info!(
                    "tinydict: wake word detected — starting recording (pre-roll {:.2} s)",
                    preroll.len() as f64 / rate.max(1) as f64
                );
                self.stop_listener();
                // Hand the listener's recent audio to the recording so words
                // spoken right after the phrase are not lost.
                self.start_recording(Some((preroll, rate)), false);
            }
            ListenerEvent::DeleteWords { count } => {
                if self.state != EngineState::Listening {
                    return; // toggled off meanwhile
                }
                log::info!("tinydict: delete-words command — deleting {count} word(s)");
                match self.do_delete_words(count) {
                    Ok(()) => log::info!("tinydict: deleted {count} word(s)"),
                    Err(e) => {
                        log::error!("tinydict: delete-words: {e}");
                        self.last_error = Some(format!("delete-words: {e}"));
                    }
                }
                // Stay in Listening: the listener keeps running.
            }
            ListenerEvent::Failed(e) => {
                self.last_error = Some(format!("wake listener: {e}"));
                self.stop_listener();
                if self.state == EngineState::Listening {
                    self.set_state(EngineState::Idle);
                } else {
                    self.set_state(self.state); // just resend the error
                }
            }
        }
    }

    fn install_trigger(&mut self) {
        // Stop the old trigger (drop → request_stop).
        self.trigger = None;
        let mut bindings = Vec::new();
        match self.cfg.trigger_spec() {
            Ok(s) => bindings.push(TriggerBinding::record(s)),
            Err(e) => {
                self.last_error = Some(format!("trigger: {e} (falling back to default)"));
                log::error!("tinydict: {e}");
                match Config::default().trigger_spec() {
                    Ok(s) => bindings.push(TriggerBinding::record(s)),
                    Err(_) => {} // no recording trigger; listening hotkey may still work
                }
            }
        }
        // Separate optional listening-mode hotkey (key or combination),
        // installed on the same platform hook/tap as the recording trigger.
        match self.cfg.listen_trigger_spec() {
            Ok(Some(s)) => bindings.push(TriggerBinding::listen(s)),
            Ok(None) => {}
            Err(e) => {
                self.last_error = Some(format!("listenTrigger: {e} (ignored)"));
                log::error!("tinydict: {e}");
            }
        }
        if bindings.is_empty() {
            return; // do not install a trigger
        }
        let tx = self.msg_tx.clone();
        self.trigger = Some(Trigger::spawn(bindings, move |ev| {
            let _ = tx.send(EngineMsg::Trigger(ev));
        }));
        log::info!("tinydict: trigger installed");
    }

    fn on_trigger(&mut self, ev: TriggerEvent) {
        log::info!("tinydict: trigger: {ev:?} (state={:?})", self.state);
        match ev {
            // Toggle mode (plan, M2): first press — start, second — stop.
            TriggerEvent::DoubleTap | TriggerEvent::Combo => match self.state {
                EngineState::Idle => self.start_recording(None, false),
                // Hotkey during listening — hand the mic over to recording.
                EngineState::Listening => {
                    self.stop_listener();
                    self.start_recording(None, false);
                }
                EngineState::Recording => self.stop_recording(),
                _ => {} // Processing/Injecting — ignored silently.
            },
            TriggerEvent::HoldStart => {
                match self.state {
                    EngineState::Idle => self.start_recording(None, true),
                    EngineState::Listening => {
                        self.stop_listener();
                        self.start_recording(None, true);
                    }
                    // In Recording/Processing/Injecting — ignored silently.
                    _ => {}
                }
            }
            TriggerEvent::HoldEnd => {
                if self.state == EngineState::Recording {
                    self.stop_recording();
                }
            }
            // Separate listening-mode hotkey: toggle wake-word listening.
            // on_toggle_listening ignores Recording/Processing/Injecting.
            TriggerEvent::ListenToggle => self.on_toggle_listening(),
        }
    }

    fn on_toggle(&mut self) {
        match self.state {
            EngineState::Idle => self.start_recording(None, false),
            EngineState::Listening => {
                // Manual toggle during listening — hand the mic to recording.
                self.stop_listener();
                self.start_recording(None, false);
            }
            EngineState::Recording => self.stop_recording(),
            _ => {}
        }
    }

    fn on_stop(&mut self) {
        if self.state == EngineState::Recording {
            self.stop_recording();
        }
    }

    fn on_cancel(&mut self) {
        match self.state {
            EngineState::Recording => self.stop_recording(),
            // ASR is blocking: cancel only the injection of the result, then end
            // the flow (resume listening if this recording came from Listening).
            EngineState::Processing => self.end_record_flow(),
            _ => {}
        }
    }

    /// Start a recording. `wake_preroll` is `Some` when the recording was
    /// triggered by the wake word: it carries the listener's recent audio (the
    /// words spoken right after the phrase) to prepend, and flags the transcript
    /// for leading-phrase stripping. Manual/hotkey recordings pass `None`.
    ///
    /// `hold` marks a hold-to-talk recording: it ends when the key is released,
    /// so the stop-by-voice monitor is **not** started — an accidental stop
    /// phrase spoken while the key is still held must not cut it short.
    fn start_recording(&mut self, wake_preroll: Option<(Vec<f32>, u32)>, hold: bool) {
        // A second start while a recording/processing is already running
        // (e.g. a duplicated trigger event) would spawn a second record
        // thread and overwrite record_stop, corrupting the flow.
        if matches!(
            self.state,
            EngineState::Recording | EngineState::Processing | EngineState::Injecting
        ) {
            return;
        }
        if self.asr.is_none() {
            self.last_error = Some("models not loaded — recording unavailable".into());
            self.set_state(self.state); // resend the error into the status
            return;
        }
        // Started from Listening (wake word / hotkey during listening)? Resume
        // listening when this recording's flow finishes (end_record_flow).
        self.resume_listening = self.state == EngineState::Listening;
        // The pre-roll contains the wake phrase itself → strip it from the transcript.
        self.strip_leading_wake = wake_preroll.is_some();
        let is_wake = self.strip_leading_wake;
        let (pre_roll, pre_roll_rate) = wake_preroll.unwrap_or((Vec::new(), 0));
        let stop = Arc::new(AtomicBool::new(false));
        self.record_stop = Some(stop.clone());
        let device = if self.cfg.mic_device.trim().is_empty() {
            None
        } else {
            Some(self.cfg.mic_device.clone())
        };
        log::info!("tinydict: recording: microphone={:?}", device);
        let max_secs = self.cfg.max_record_sec;
        let tx = self.msg_tx.clone();

        // Stop-by-voice: tap the recording stream into a monitor session.
        // Skipped for hold-to-talk: those end on key release, and an accidental
        // stop phrase while the key is still held must not cut the recording.
        // Wake-word recordings ALWAYS get a monitor (the effective stop
        // phrase, falling back to the wake phrase): without one a wake
        // recording has no end at all except maxRecordSec (120 s) or a
        // hotkey press, so the user sees "nothing happens" after the wake
        // word and no transcription ever appears.
        let use_stop_monitor =
            (self.cfg.wake_word.stop_by_voice || is_wake) && !hold;
        self.stop_by_voice_active = use_stop_monitor;
        let tap = if use_stop_monitor {
            Some(audio::ChunkBuf::new(128))
        } else {
            None
        };
        let tap_for_record = tap.clone();
        let stop_for_monitor = stop.clone();

        std::thread::Builder::new()
            .name("tinydict-record".into())
            .spawn(move || {
                let res = audio::record(audio::RecordParams {
                    device: device.as_deref(),
                    max_secs,
                    stop,
                    tap: tap_for_record,
                    pre_roll,
                    pre_roll_rate,
                });
                let _ = tx.send(EngineMsg::RecordDone(res));
            })
            .expect("spawn record thread");

        if let Some(tap) = tap {
            if let Some(asr) = self.asr.clone() {
                let phrase = self.cfg.wake_word.effective_stop_phrase();
                let langs = self.listener_langs_for(&phrase);
                let monitor = wakeword::StopMonitor::spawn(
                    asr,
                    phrase,
                    self.cfg.wake_word.phonetic && self.espeak_data.is_some(),
                    self.espeak_data.clone().unwrap_or_else(std::env::temp_dir),
                    langs,
                    tap,
                    stop_for_monitor,
                );
                self.stop_monitor = Some(monitor);
            }
        }
        self.set_state(EngineState::Recording);
    }

    fn stop_recording(&mut self) {
        if let Some(stop) = self.record_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn stop_stop_monitor(&mut self) {
        if let Some(mut m) = self.stop_monitor.take() {
            m.stop();
        }
    }

    fn on_record_done(&mut self, res: Result<(Vec<f32>, u32), String>) {
        self.record_stop = None;
        self.stop_by_voice_active = false;
        self.stop_stop_monitor();
        match res {
            Ok((samples, _rate)) => {
                // Audio level diagnostics: tell apart a silent/dead input from
                // real voice. RMS ~0 ⇒ the device delivered silence; peak near
                // 1 with high RMS ⇒ clipping. Helps diagnose "garbage" transcripts.
                let (rms, peak) = audio_level(&samples);
                log::info!(
                    "tinydict: recording done: {} samples ({:.2} s @ 16 kHz), rms={rms:.4}, peak={peak:.4}",
                    samples.len(),
                    samples.len() as f64 / 16_000.0
                );
                let min_samples = 16_000 / 4; // >= 250 ms
                if samples.len() < min_samples {
                    self.last_error = Some("too little audio recorded".into());
                    self.end_record_flow();
                    return;
                }
                if rms < 1e-4 {
                    // A stream that "works" but delivers only zeros is the
                    // signature of a denied microphone (macOS TCC: no
                    // NSMicrophoneUsageDescription / permission revoked).
                    // ASR on silence returns an empty transcript and the
                    // flow would end silently — surface it instead.
                    log::error!(
                        "tinydict: recording is pure silence (rms={rms:.6}) — \
                         microphone permission denied? Grant TinyDict access \
                         in System Settings → Privacy & Security → Microphone"
                    );
                    self.last_error = Some(
                        "microphone delivered silence — grant microphone access \
                         in System Settings (Privacy & Security → Microphone)"
                            .into(),
                    );
                    self.end_record_flow();
                    return;
                }
                self.set_state(EngineState::Processing);
                let lang = self.cfg.language;
                let tx = self.msg_tx.clone();
                let asr = self.asr.clone();
                std::thread::Builder::new()
                    .name("tinydict-asr".into())
                    .spawn(move || {
                        let res = match asr {
                            Some(engine) => {
                                // auto → tinylid; when uncertain — ru (plan).
                                let lang_code: &str = match lang.code() {
                                    Some(c) => c,
                                    None => engine
                                        .detect_language(&samples)
                                        .unwrap_or("ru"),
                                };
                                log::info!("tinydict: transcribing as '{lang_code}'");
                                Ok(engine.transcribe(&samples, lang_code).to_string())
                            }
                            None => Err("ASR not initialized".to_string()),
                        };
                        let _ = tx.send(EngineMsg::AsrDone(res));
                    })
                    .expect("spawn asr thread");
            }
            Err(e) => {
                log::error!("tinydict: recording: {e}");
                self.last_error = Some(format!("recording: {e}"));
                self.end_record_flow();
            }
        }
    }

    fn on_asr_done(&mut self, res: Result<String, String>) {
        // If cancel arrived while we were processing — do not inject.
        if self.state != EngineState::Processing {
            return;
        }
        match res {
            Ok(text) if text.trim().is_empty() => {
                // Silence / unrecognized — end the flow silently (resume listening
                // if this recording came from Listening).
                self.end_record_flow();
            }
            Ok(text) => {
                // Drop a trailing stop word: it ended the recording, so it is a
                // command, not content (only when stop-by-voice is enabled).
                let text = self.transcript_for_injection(&text);
                if text.trim().is_empty() {
                    // The transcript was only the stop word — nothing to inject.
                    self.end_record_flow();
                } else if self.cfg.delete_words.enabled
                    && let Some(n) = wakeword::match_delete_transcript(
                        &text,
                        &self.cfg.delete_words.template,
                        self.cfg.delete_words.max_words,
                    ) {
                    // Hotkey path: the whole transcript is the delete command.
                    // Checked only here, after ASR — a recording started by a
                    // wake word is never interrupted by this.
                    log::info!("tinydict: delete-words command in transcript (n={n})");
                    self.set_state(EngineState::Injecting);
                    match self.do_delete_words(n) {
                        Ok(()) => {
                            self.last_transcript = Some(text.clone());
                            self.last_error = None;
                            log::info!("tinydict: deleted {n} word(s)");
                        }
                        Err(e) => {
                            log::error!("tinydict: delete-words: {e}");
                            self.last_error = Some(format!("delete-words: {e}"));
                        }
                    }
                    self.end_record_flow();
                } else {
                    let preview: String = text.chars().take(160).collect();
                    log::info!(
                        "tinydict: transcript ({} chars): {}",
                        text.chars().count(),
                        preview
                    );
                    self.set_state(EngineState::Injecting);
                    let injection: Injection = self.cfg.injection;
                    let inject_result = match &self.opts.inject {
                        Some(f) => f(text.clone(), injection),
                        None => inject(&text, injection),
                    };
                    match inject_result {
                        Ok(()) => {
                            self.last_transcript = Some(text.clone());
                            self.last_error = None;
                            log::info!(
                                "tinydict: text injected ({} chars)",
                                text.chars().count()
                            );
                        }
                        Err(e) => {
                            log::error!("tinydict: injection: {e}");
                            self.last_error = Some(format!("injection: {e}"));
                        }
                    }
                    self.end_record_flow();
                }
            }
            Err(e) => {
                log::error!("tinydict: ASR: {e}");
                self.last_error = Some(format!("ASR: {e}"));
                self.end_record_flow();
            }
        }
    }
}

/// Receiving from two channels without select: poll + a short block on msg_rx.
/// The worker is not hot; 20 ms of command latency is unnoticeable.
fn recv_merged(msg_rx: &Receiver<EngineMsg>, cmd_rx: &Receiver<EngineCmd>) -> Option<EngineMsg> {
    loop {
        if let Ok(cmd) = cmd_rx.try_recv() {
            return Some(EngineMsg::Cmd(cmd));
        }
        if let Ok(m) = msg_rx.try_recv() {
            return Some(m);
        }
        match msg_rx.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok(m) => return Some(m),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Root-mean-square and peak amplitude of a mono f32 buffer (both in [-1, 1]).
/// Diagnostics only: rms ≈ 0 means the input device delivered (near) silence.
fn audio_level(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum = 0.0f64;
    let mut peak = 0.0f32;
    for &v in samples {
        sum += (v as f64) * (v as f64);
        let a = v.abs();
        if a > peak {
            peak = a;
        }
    }
    let rms = (sum / samples.len() as f64).sqrt() as f32;
    (rms, peak)
}