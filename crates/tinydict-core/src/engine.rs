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
use crate::audio::{self, RecordParams};
use crate::bundle::{self, ModelPaths};
use crate::config::{Config, Injection};
use crate::inject::inject;
use crate::trigger::{Trigger, TriggerEvent, TriggerSpec};

/// Current engine state (for the tray icon / tooltip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum EngineState {
    Idle,
    /// Unpacking/loading models (first run).
    PreparingModels,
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
    /// Shut down the engine.
    Quit,
}

/// Messages to the worker thread.
enum EngineMsg {
    Trigger(TriggerEvent),
    RecordDone(Result<(Vec<f32>, u32), String>),
    AsrDone(Result<String, String>),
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
    state: EngineState,
    last_error: Option<String>,
    last_transcript: Option<String>,
    /// Trigger (kept until reload/quit).
    trigger: Option<Trigger>,
    /// Stop flag for the current recording (hold-end / stop / cancel / limit).
    record_stop: Option<Arc<AtomicBool>>,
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
        state: EngineState::PreparingModels,
        last_error: None,
        last_transcript: None,
        trigger: None,
        record_stop: None,
        msg_tx: msg_tx.clone(),
        status_tx: status_tx.clone(),
        opts,
    };

    w.set_state(EngineState::PreparingModels);
    w.load_config_and_models();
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
            }
            EngineMsg::Trigger(ev) => w.on_trigger(ev),
            EngineMsg::RecordDone(res) => w.on_record_done(res),
            EngineMsg::AsrDone(res) => w.on_asr_done(res),
        }
    }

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
    }

    fn install_trigger(&mut self) {
        // Stop the old trigger (drop → request_stop).
        self.trigger = None;
        let spec: TriggerSpec = match self.cfg.trigger_spec() {
            Ok(s) => s,
            Err(e) => {
                self.last_error = Some(format!("trigger: {e} (falling back to default)"));
                log::error!("tinydict: {e}");
                match Config::default().trigger_spec() {
                    Ok(s) => s,
                    Err(_) => return, // do not install a trigger
                }
            }
        };
        let tx = self.msg_tx.clone();
        self.trigger = Some(Trigger::spawn(spec, move |ev| {
            let _ = tx.send(EngineMsg::Trigger(ev));
        }));
        log::info!("tinydict: trigger installed");
    }

    fn on_trigger(&mut self, ev: TriggerEvent) {
        log::info!("tinydict: trigger: {ev:?} (state={:?})", self.state);
        match ev {
            // Toggle mode (plan, M2): first press — start, second — stop.
            TriggerEvent::DoubleTap | TriggerEvent::Combo => match self.state {
                EngineState::Idle => self.start_recording(),
                EngineState::Recording => self.stop_recording(),
                _ => {} // Processing/Injecting — ignored silently.
            },
            TriggerEvent::HoldStart => {
                if self.state == EngineState::Idle {
                    self.start_recording();
                }
                // In Recording/Processing/Injecting — ignored silently.
            }
            TriggerEvent::HoldEnd => {
                if self.state == EngineState::Recording {
                    self.stop_recording();
                }
            }
        }
    }

    fn on_toggle(&mut self) {
        match self.state {
            EngineState::Idle => self.start_recording(),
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
            // ASR is blocking: cancel only the injection of the result.
            EngineState::Processing => self.set_state(EngineState::Idle),
            _ => {}
        }
    }

    fn start_recording(&mut self) {
        if self.asr.is_none() {
            self.last_error = Some("models not loaded — recording unavailable".into());
            self.set_state(self.state); // resend the error into the status
            return;
        }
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
        std::thread::Builder::new()
            .name("tinydict-record".into())
            .spawn(move || {
                let res = audio::record(RecordParams {
                    device: device.as_deref(),
                    max_secs,
                    stop,
                });
                let _ = tx.send(EngineMsg::RecordDone(res));
            })
            .expect("spawn record thread");
        self.set_state(EngineState::Recording);
    }

    fn stop_recording(&mut self) {
        if let Some(stop) = self.record_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn on_record_done(&mut self, res: Result<(Vec<f32>, u32), String>) {
        self.record_stop = None;
        match res {
            Ok((samples, _rate)) => {
                log::info!(
                    "tinydict: recording done: {} samples ({:.2} s @ 16 kHz)",
                    samples.len(),
                    samples.len() as f64 / 16_000.0
                );
                let min_samples = 16_000 / 4; // >= 250 ms
                if samples.len() < min_samples {
                    self.last_error = Some("too little audio recorded".into());
                    self.set_state(EngineState::Idle);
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
                self.set_state(EngineState::Idle);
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
                // Silence / unrecognized — go to Idle silently.
                self.set_state(EngineState::Idle);
            }
            Ok(text) => {
                self.set_state(EngineState::Injecting);
                let injection: Injection = self.cfg.injection;
                match inject(&text, injection) {
                    Ok(()) => {
                        self.last_transcript = Some(text.clone());
                        self.last_error = None;
                        log::info!("tinydict: text injected ({} chars)", text.chars().count());
                    }
                    Err(e) => {
                        log::error!("tinydict: injection: {e}");
                        self.last_error = Some(format!("injection: {e}"));
                    }
                }
                self.set_state(EngineState::Idle);
            }
            Err(e) => {
                log::error!("tinydict: ASR: {e}");
                self.last_error = Some(format!("ASR: {e}"));
                self.set_state(EngineState::Idle);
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