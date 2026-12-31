//! Triggers for starting recording.
//!
//! An abstraction over platform-dependent global hooks:
//! - Windows: WH_KEYBOARD_LL (double-tap / hold) + RegisterHotKey (combos);
//! - macOS: CGEventTap listen-only (double-tap / hold) + Carbon
//!   RegisterEventHotKey (combos, without an Accessibility permission);
//! - Linux/dev: a stub (triggers unavailable).
//!
//! All events are pass-through (plan: "we swallow nothing"): worst case
//! a double-tap yields an extra recording that ends silently.

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;
mod noop;

pub use noop::NoopTrigger;

/// Trigger event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    /// Double press of a rare key.
    DoubleTap,
    /// Pressed and held (start of hold-to-talk).
    HoldStart,
    /// Released after a hold (end of recording).
    HoldEnd,
    /// A hotkey combination fired.
    Combo,
    /// The separate listening-mode hotkey fired (toggle wake-word listening).
    ListenToggle,
}

/// Double-tap configuration.
#[derive(Debug, Clone, Copy)]
pub struct DoubleTapConfig {
    /// Rare key code: VK (Windows) / CGKeyCode (macOS).
    pub keycode: u32,
    /// Maximum interval between two presses, ms.
    pub window_ms: u32,
    /// `true` if the key arrives as flagsChanged (Fn/Globe on macOS).
    pub flags_based: bool,
}

/// Key combination for the "hotkey" mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Combo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Meta: Win on Windows, Cmd on macOS.
    pub meta: bool,
    /// Key code: VK (Windows) / CGKeyCode (macOS).
    pub keycode: u32,
}

/// What to listen for: one of the trigger modes from the config.
#[derive(Debug, Clone, Copy)]
pub enum TriggerSpec {
    /// Double press of a rare key.
    DoubleTap(DoubleTapConfig),
    /// Hold-to-talk: keyDown → start, keyUp → stop.
    Hold { keycode: u32 },
    /// Hotkey combination.
    Combo(Combo),
    /// Single clean press of a key (used for the listening-mode hotkey).
    KeyPress {
        keycode: u32,
        flags_based: bool,
    },
}

/// One installed binding: a spec plus whether it toggles listening mode
/// (the separate optional hotkey) instead of starting a recording.
#[derive(Debug, Clone, Copy)]
pub struct TriggerBinding {
    pub spec: TriggerSpec,
    pub listen: bool,
}

impl TriggerBinding {
    pub fn record(spec: TriggerSpec) -> Self {
        Self { spec, listen: false }
    }
    pub fn listen(spec: TriggerSpec) -> Self {
        Self { spec, listen: true }
    }
}

/// Stop state shared between [`Trigger`] (drop) and the platform
/// thread (run). All fields are atoms, no locks (callback context).
pub struct StopState {
    /// Trigger thread tid (Windows: PostThreadMessageW to exit the pump).
    pub tid: AtomicU32,
    /// HHOOK (Windows low-level hook).
    pub hook: AtomicPtr<()>,
    /// CFRunLoopRef (macOS: CFRunLoopStop to exit the run loop).
    pub runloop: AtomicPtr<()>,
    /// EventHotKeyRef (macOS Carbon).
    pub hotkey: AtomicPtr<()>,
    /// EventHandlerRef (macOS Carbon).
    pub handler: AtomicPtr<()>,
    /// Second Carbon hotkey (the listening hotkey).
    pub hotkey2: AtomicPtr<()>,
    /// Second Carbon handler.
    pub handler2: AtomicPtr<()>,
    /// General "liveness" (noop triggers wake up on timeout).
    pub alive: AtomicBool,
}

impl StopState {
    pub fn new() -> Self {
        Self {
            tid: AtomicU32::new(0),
            hook: AtomicPtr::new(std::ptr::null_mut()),
            runloop: AtomicPtr::new(std::ptr::null_mut()),
            hotkey: AtomicPtr::new(std::ptr::null_mut()),
            handler: AtomicPtr::new(std::ptr::null_mut()),
            hotkey2: AtomicPtr::new(std::ptr::null_mut()),
            handler2: AtomicPtr::new(std::ptr::null_mut()),
            alive: AtomicBool::new(true),
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn request_stop(&self) {
        self.alive.store(false, Ordering::Relaxed);
        platform_request_stop(self);
    }
}

/// Platform part of the stop (called from [`StopState::request_stop`]).
fn platform_request_stop(state: &StopState) {
    #[cfg(target_os = "windows")]
    windows::request_stop(state);
    #[cfg(target_os = "macos")]
    macos::request_stop(state);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = state;
    }
}

/// A running trigger. Stops on drop (the platform thread terminates).
pub struct Trigger {
    stop: std::sync::Arc<StopState>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Trigger {
    /// Creates a trigger and runs it in a separate thread (message loop).
    ///
    /// `on_event` is called from the platform callback context — it must
    /// be fast (sending into a channel) and `Send + Sync + 'static`.
    /// All bindings share one platform hook/tap, so the recording trigger
    /// and the optional listening hotkey coexist without overwriting each
    /// other's shared state.
    pub fn spawn(
        bindings: Vec<TriggerBinding>,
        on_event: impl Fn(TriggerEvent) + Send + Sync + 'static,
    ) -> Self {
        let stop = std::sync::Arc::new(StopState::new());
        let stop_thread = stop.clone();
        let on_event = std::sync::Arc::new(on_event);
        let mut inner = platform_trigger(bindings, on_event, stop_thread);
        let handle = std::thread::Builder::new()
            .name("tinydict-trigger".into())
            .spawn(move || inner.run())
            .expect("spawn trigger thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for Trigger {
    fn drop(&mut self) {
        // Stop, then wait for the platform thread to actually exit before
        // the next trigger is spawned. Without the join, a reload
        // (e.g. a language switch) can leave the old tap thread and the
        // new one running at the same time: both write the shared
        // callback state, events fire twice, and a double start_recording
        // crashes the next recording.
        self.stop.request_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn platform_trigger(
    bindings: Vec<TriggerBinding>,
    on_event: std::sync::Arc<dyn Fn(TriggerEvent) + Send + Sync>,
    stop: std::sync::Arc<StopState>,
) -> Box<dyn TriggerInner> {
    #[cfg(target_os = "windows")]
    {
        return Box::new(windows::WindowsTrigger::new(bindings, on_event, stop));
    }
    #[cfg(target_os = "macos")]
    {
        return Box::new(macos::MacosTrigger::new(bindings, on_event, stop));
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (bindings, on_event);
        Box::new(NoopTrigger::new(stop))
    }
}

trait TriggerInner: Send {
    fn run(&mut self);
}

/// Double-tap detector (platform-independent logic, testable).
///
/// Counts only "clean" presses: the key must be released between
/// presses (auto-repeat is ignored — see the hook wrapper).
#[derive(Clone)]
pub struct DoubleTapDetector {
    window: std::time::Duration,
    last_down: Option<std::time::Instant>,
}

impl DoubleTapDetector {
    pub fn new(window_ms: u32) -> Self {
        Self {
            window: std::time::Duration::from_millis(u64::from(window_ms)),
            last_down: None,
        }
    }

    /// Report a press (the key was released beforehand); returns true
    /// if this is a double tap.
    pub fn on_key_down(&mut self, now: std::time::Instant) -> bool {
        match self.last_down {
            Some(prev) if now.duration_since(prev) <= self.window => {
                self.last_down = None;
                true
            }
            _ => {
                self.last_down = Some(now);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubletap_within_window() {
        let mut d = DoubleTapDetector::new(300);
        let t0 = std::time::Instant::now();
        assert!(!d.on_key_down(t0));
        assert!(d.on_key_down(t0 + std::time::Duration::from_millis(120)));
        // After firing, the counter resets.
        assert!(!d.on_key_down(t0 + std::time::Duration::from_millis(200)));
    }

    #[test]
    fn doubletap_outside_window() {
        let mut d = DoubleTapDetector::new(300);
        let t0 = std::time::Instant::now();
        assert!(!d.on_key_down(t0));
        assert!(!d.on_key_down(t0 + std::time::Duration::from_millis(500)));
    }

    #[test]
    fn trigger_drop_joins_platform_thread() {
        // Dropping a Trigger must wait for its thread: a reload that
        // spawns the next trigger before the old one exits lets both
        // threads own the platform hook at once.
        let trigger = Trigger::spawn(Vec::new(), |_| {});
        drop(trigger); // must return (thread joined), not hang or panic
    }

    #[test]
    fn noop_trigger_runs_and_stops() {
        let stop = std::sync::Arc::new(StopState::new());
        let mut t = NoopTrigger::new(stop.clone());
        // Stop from "another thread".
        let stop2 = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            stop2.request_stop();
        });
        t.run(); // should terminate after request_stop
        assert!(!stop.is_alive());
    }
}