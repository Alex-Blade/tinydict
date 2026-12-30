//! macOS trigger: CGEventTap (listen-only) for double-tap / hold + Carbon
//! `RegisterEventHotKey` for combos.
//!
//! Decisions (see the plan):
//! - raw FFI instead of the high-level `core_graphics::CGEventTap`: the callback
//!   needs access to the tap port to re-enable it on `TapDisabledByTimeout`;
//! - the Carbon hook works without an Accessibility permission; its handler
//!   arrives on the application's main run loop (in Tauri it is spun by winit),
//!   so for combo mode our thread simply waits for the stop;
//! - all events are pass-through (listen-only tap + returning the event).
//!
//! State lives in a `static Mutex`: both the tap callback and the Carbon
//! handler may be called from different threads.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};

use super::{Combo, DoubleTapDetector, StopState, TriggerEvent, TriggerInner, TriggerSpec};

// ---------------------------------------------------------------------------
// FFI: CoreGraphics
// ---------------------------------------------------------------------------

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: i32,
        place: i32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> *mut c_void; // CFMachPortRef
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: i64) -> i64;
    fn CGEventGetFlags(event: *mut c_void) -> u64;
    /// True if Input Monitoring is granted. Without it `CGEventTapCreate`
    /// still returns a tap, but it only delivers events while this app is
    /// frontmost — so the trigger must not be created yet.
    fn CGPreflightListenEventAccess() -> bool;
}

type CGEventTapCallBack =
    unsafe extern "C" fn(*mut c_void, i32, *mut c_void, *mut c_void) -> *mut c_void;

const K_CF_SESSION_EVENT_TAP: i32 = 1; // kCGSessionEventTap
const K_CG_HEAD_INSERT_EVENT_TAP: i32 = 0; // kCGHeadInsertEventTap
const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

const CG_EVENT_TYPE_KEY_DOWN: i32 = 10;
const CG_EVENT_TYPE_KEY_UP: i32 = 11;
const CG_EVENT_TYPE_FLAGS_CHANGED: i32 = 12;
const CG_EVENT_TYPE_TAP_DISABLED_BY_TIMEOUT: i32 = i32::MAX - 1; // 0xFFFFFFFE
const CG_EVENT_TYPE_TAP_DISABLED_BY_USER_INPUT: i32 = i32::MAX; // 0xFFFFFFFF

const CG_EVENT_FIELD_KEYBOARD_KEYCODE: i64 = 9; // kCGKeyboardEventKeycode

// ---------------------------------------------------------------------------
// FFI: CoreFoundation (run loop)
// ---------------------------------------------------------------------------

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void; // CFRunLoopSourceRef
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: *mut c_void);
    static kCFRunLoopCommonModes: *const c_void;
}

// ---------------------------------------------------------------------------
// FFI: Carbon (RegisterEventHotKey) — cross-checked against tauri-apps/global-hotkey
// ---------------------------------------------------------------------------

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        hot_key_id: EventHotKeyID,
        target: *mut c_void,
        options: u32,
        out_ref: *mut *mut c_void,
    ) -> i32; // OSStatus
    fn UnregisterEventHotKey(hot_key: *mut c_void) -> i32;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: EventHandlerUPP,
        num_types: u32,
        event_types: *const EventTypeSpec,
        user_context: *mut c_void,
        out_ref: *mut *mut c_void,
    ) -> i32;
    fn RemoveEventHandler(handler_ref: *mut c_void) -> i32;
    fn GetEventParameter(
        event: *mut c_void,
        desc_name: u32,
        desc_type: u32,
        desired_type: *mut u32,
        input_size: u32,
        actual_size: *mut u32,
        output: *mut c_void,
    ) -> i32;
}

#[repr(C, packed(2))]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

#[repr(C, packed(2))]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

type EventHandlerUPP =
    Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32>;

const K_EVENT_CLASS_KEYBOARD: u32 = 1_801_812_322; // 'keyb'
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = 757_935_405;
const TYPE_EVENT_HOT_KEY_ID: u32 = 1_751_869_796; // 'hkhd'
const NO_ERR: i32 = 0;
/// eventNotHandledErr (CarbonEvents.h).
const EVENT_NOT_HANDLED: i32 = -8984;

/// Signature of our hotkey ('TDCT' = "TinyDict").
const HOTKEY_SIGNATURE: u32 = 0x5444_4354;
/// Hotkey identifier within the signature.
const HOTKEY_ID: u32 = 1;

// ---------------------------------------------------------------------------
// Callback state
// ---------------------------------------------------------------------------

struct CallbackState {
    keycode: u32,
    hold_mode: bool,
    flags_based: bool,
    /// CGEventFlags bit for this key (modifiers / Fn only; 0 otherwise).
    flag_bit: u64,
    /// Previous state of `flag_bit` (for edge detection of flagsChanged).
    flag_was_down: bool,
    /// The key is currently pressed (ignore auto-repeat).
    is_down: bool,
    detector: DoubleTapDetector,
    on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>,
    /// Mach port of the tap (for re-enabling on timeout). Null — combo mode.
    port: *mut c_void,
    /// Install generation: cleanup of a dying trigger must not clear the
    /// state installed by the next trigger on config reload.
    generation: u64,
}

static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// CGEventFlags bit for a modifier / Fn keycode, or `None` for ordinary
/// keys. Real hardware reports modifier presses only as `flagsChanged`
/// (no `keyDown`/`keyUp`), so a tap masked with keyDown/keyUp alone never
/// sees RCommand/RControl/RShift/ROption/Fn at all.
fn flag_bit_for_keycode(keycode: u32) -> Option<u64> {
    Some(match keycode {
        0x36 => 0x0010_0010, // kVK_RightCommand
        0x37 => 0x0010_0008, // kVK_Command
        0x38 => 0x0002_0002, // kVK_Shift (left)
        0x3C => 0x0002_0004, // kVK_RightShift
        0x3A => 0x0008_0020, // kVK_Option (left)
        0x3D => 0x0008_0040, // kVK_RightOption
        0x3B => 0x0004_0001, // kVK_Control (left)
        0x3E => 0x0004_2000, // kVK_RightControl
        0x3F => 0x0080_0000, // kVK_Function (Fn/Globe)
        _ => return None,
    })
}

// Safety: state is protected by a Mutex; CallbackState: Send (all fields are Send).
unsafe impl Send for CallbackState {}

static CB_STATE: Mutex<Option<CallbackState>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<CallbackState>> {
    CB_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

unsafe extern "C" fn tap_callback(
    _proxy: *mut c_void,
    event_type: i32,
    event: *mut c_void,
    _refcon: *mut c_void,
) -> *mut c_void {
    unsafe {
        let mut st = state();
        let Some(st) = st.as_mut() else {
            return event;
        };

        // The tap was disabled by the system (timeout / user input) — re-enable it.
        if event_type == CG_EVENT_TYPE_TAP_DISABLED_BY_TIMEOUT
            || event_type == CG_EVENT_TYPE_TAP_DISABLED_BY_USER_INPUT
        {
            if !st.port.is_null() {
                CGEventTapEnable(st.port, true);
            }
            return event;
        }

        if st.flags_based {
            // Modifiers / Fn arrive as flagsChanged only: catch the flag edges.
            // The event carries the keycode of the modifier that changed, so
            // ignore flagsChanged for other modifiers.
            if event_type != CG_EVENT_TYPE_FLAGS_CHANGED {
                return event;
            }
            let keycode = CGEventGetIntegerValueField(event, CG_EVENT_FIELD_KEYBOARD_KEYCODE) as u32;
            if keycode != st.keycode {
                return event;
            }
            let down = CGEventGetFlags(event) & st.flag_bit != 0;
            let down_edge = down && !st.flag_was_down;
            let up_edge = !down && st.flag_was_down;
            st.flag_was_down = down;
            if down_edge {
                log::info!(
                    "tinydict: tap: flagsChanged down keycode={keycode:#X} hold_mode={}",
                    st.hold_mode
                );
                handle_press(st);
            } else if up_edge {
                log::info!("tinydict: tap: flagsChanged up keycode={keycode:#X}");
                handle_release(st);
            }
            return event;
        }

        let keycode = CGEventGetIntegerValueField(event, CG_EVENT_FIELD_KEYBOARD_KEYCODE) as u32;
        if keycode != st.keycode {
            return event;
        }
        match event_type {
            CG_EVENT_TYPE_KEY_DOWN => {
                if !st.is_down {
                    st.is_down = true;
                    // Diagnostic: proves the tap actually saw the press.
                    // A key reaching the focused app (e.g. typed in a
                    // terminal) only proves the listen-only tap passed it
                    // through — with Accessibility missing, the tap is
                    // never created and this line never appears.
                    log::info!(
                        "tinydict: tap: keyDown keycode={keycode:#X} hold_mode={}",
                        st.hold_mode
                    );
                    handle_press(st);
                }
                // else: auto-repeat — ignore.
            }
            CG_EVENT_TYPE_KEY_UP => {
                if st.is_down {
                    st.is_down = false;
                    log::info!("tinydict: tap: keyUp keycode={keycode:#X}");
                    handle_release(st);
                }
            }
            _ => {}
        }
        event
    }
}

fn handle_press(st: &mut CallbackState) {
    if st.hold_mode {
        (st.on_event)(TriggerEvent::HoldStart);
    } else if st.detector.on_key_down(std::time::Instant::now()) {
        (st.on_event)(TriggerEvent::DoubleTap);
    }
}

fn handle_release(st: &mut CallbackState) {
    if st.hold_mode {
        (st.on_event)(TriggerEvent::HoldEnd);
    }
}

unsafe extern "C" fn carbon_handler(
    _next: *mut c_void,
    event: *mut c_void,
    _user_context: *mut c_void,
) -> i32 {
    unsafe {
        let mut id = EventHotKeyID {
            signature: 0,
            id: 0,
        };
        let status = GetEventParameter(
            event,
            K_EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            std::ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>() as u32,
            std::ptr::null_mut(),
            &mut id as *mut EventHotKeyID as *mut c_void,
        );
        if status != NO_ERR {
            return EVENT_NOT_HANDLED;
        }
        if id.signature != HOTKEY_SIGNATURE || id.id != HOTKEY_ID {
            return EVENT_NOT_HANDLED;
        }
        let mut st = state();
        if let Some(st) = st.as_mut() {
            (st.on_event)(TriggerEvent::Combo);
        }
        NO_ERR
    }
}

// ---------------------------------------------------------------------------
// Trigger
// ---------------------------------------------------------------------------

pub struct MacosTrigger {
    spec: TriggerSpec,
    on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>,
    stop: Arc<StopState>,
}

impl MacosTrigger {
    pub fn new(
        spec: TriggerSpec,
        on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>,
        stop: Arc<StopState>,
    ) -> Self {
        Self {
            spec,
            on_event,
            stop,
        }
    }
}

/// Stop from [`super::Trigger::drop`]: invalidate the tap, unregister the hotkey,
/// wake up the run loop.
pub fn request_stop(stop_state: &StopState) {
    let port = stop_state.hook.load(Ordering::Acquire);
    if !port.is_null() {
        unsafe {
            CFMachPortInvalidate(port as *mut c_void);
        }
        stop_state.hook.store(std::ptr::null_mut(), Ordering::Release);
    }
    let hotkey = stop_state.hotkey.load(Ordering::Acquire);
    if !hotkey.is_null() {
        unsafe {
            UnregisterEventHotKey(hotkey as *mut c_void);
        }
        stop_state.hotkey.store(std::ptr::null_mut(), Ordering::Release);
    }
    let handler = stop_state.handler.load(Ordering::Acquire);
    if !handler.is_null() {
        unsafe {
            RemoveEventHandler(handler as *mut c_void);
        }
        stop_state.handler.store(std::ptr::null_mut(), Ordering::Release);
    }
    let rl = stop_state.runloop.load(Ordering::Acquire);
    if !rl.is_null() {
        unsafe {
            CFRunLoopStop(rl as *mut c_void);
        }
    }
    // In case of combo mode (the run loop is not spinning) — wake up the park.
    stop_state
        .runloop
        .store(std::ptr::null_mut(), Ordering::Release);
}

impl TriggerInner for MacosTrigger {
    fn run(&mut self) {
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        let (keycode, hold_mode, window_ms) = match self.spec {
            TriggerSpec::DoubleTap(dt) => (dt.keycode, false, dt.window_ms),
            TriggerSpec::Hold { keycode } => (keycode, true, 0),
            TriggerSpec::Combo(_) => (0, false, 0),
        };
        // Modifiers / Fn are flagsChanged-only, for both double-tap and hold
        // (the old code special-cased only DoubleTap+Fn, so hold/doubletap on
        // the default RCommand/RControl never fired).
        let flag_bit = if matches!(self.spec, TriggerSpec::Combo(_)) {
            None
        } else {
            flag_bit_for_keycode(keycode)
        };
        let flags_based = flag_bit.is_some();

        // Carbon hotkey for combo mode. The shared state must be installed
        // BEFORE registering: carbon_handler reads it, and previously combo
        // mode never set it, so every hotkey press was silently dropped
        // despite "carbon hotkey registered" in the log.
        if let TriggerSpec::Combo(combo) = self.spec {
            *state() = Some(CallbackState {
                keycode: 0,
                hold_mode: false,
                flags_based: false,
                flag_bit: 0,
                flag_was_down: false,
                is_down: false,
                detector: DoubleTapDetector::new(0),
                on_event: self.on_event.clone(),
                port: std::ptr::null_mut(),
                generation,
            });
            register_carbon(&combo, &self.stop);
        }

        // CGEventTap for double-tap / hold (combo mode does not create a tap).
        //
        // Input Monitoring gates the tap, but `CGEventTapCreate` does NOT
        // return NULL without it: the tap is created and only delivers
        // events while this app is frontmost. So gate creation on
        // `CGPreflightListenEventAccess` and retry every 2 s while alive,
        // so a grant in System Settings takes effect without a restart
        // (and log the failure once).
        if !matches!(self.spec, TriggerSpec::Combo(_)) {
            let mask: u64 = if flags_based {
                1u64 << CG_EVENT_TYPE_FLAGS_CHANGED
            } else {
                (1u64 << CG_EVENT_TYPE_KEY_DOWN) | (1u64 << CG_EVENT_TYPE_KEY_UP)
            };
            log::info!(
                "tinydict: trigger spec: hold_mode={hold_mode} keycode={keycode:#X} \
                 flags_based={flags_based} mask={mask:#X}"
            );
            let mut port: *mut c_void = std::ptr::null_mut();
            let mut reported_failure = false;
            while self.stop.is_alive() {
                if !unsafe { CGPreflightListenEventAccess() } {
                    if !reported_failure {
                        reported_failure = true;
                        log::error!(
                            "tinydict: Input Monitoring not granted — the \
                             key trigger only works while TinyDict is \
                             frontmost until granted. Enable TinyDict in \
                             System Settings → Privacy & Security → Input \
                             Monitoring; retrying every 2 s"
                        );
                    }
                    std::thread::park_timeout(std::time::Duration::from_secs(2));
                    continue;
                }
                port = unsafe {
                    CGEventTapCreate(
                        K_CF_SESSION_EVENT_TAP,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                        mask,
                        tap_callback,
                        std::ptr::null_mut(),
                    )
                };
                if !port.is_null() {
                    if reported_failure {
                        log::info!(
                            "tinydict: Input Monitoring granted — creating \
                             the key trigger now"
                        );
                    }
                    break;
                }
                if !reported_failure {
                    reported_failure = true;
                    log::error!(
                        "tinydict: CGEventTapCreate failed — grant \
                         Accessibility / Input Monitoring for TinyDict in \
                         System Settings; retrying every 2 s until granted"
                    );
                }
                std::thread::park_timeout(std::time::Duration::from_secs(2));
            }
            if !port.is_null() {
                log::info!(
                    "tinydict: CGEventTap created (keycode={keycode:#X}, \
                     flags_based={flags_based})"
                );
                *state() = Some(CallbackState {
                    keycode,
                    hold_mode,
                    flags_based,
                    flag_bit: flag_bit.unwrap_or(0),
                    flag_was_down: false,
                    is_down: false,
                    detector: DoubleTapDetector::new(window_ms),
                    on_event: self.on_event.clone(),
                    port,
                    generation,
                });
                self.stop.hook.store(port as *mut (), Ordering::Release);
                unsafe {
                    CGEventTapEnable(port, true);
                    let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
                    let rl = CFRunLoopGetCurrent();
                    self.stop.runloop.store(rl as *mut (), Ordering::Release);
                    CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                }
                // Block the thread on the run loop; exit — CFRunLoopStop from
                // request_stop (Trigger drop).
                unsafe { CFRunLoopRun() };
            }
        }

        // Combo mode: Carbon events arrive on the application's main run loop;
        // here we simply wait for the stop.
        while self.stop.is_alive() {
            std::thread::park_timeout(std::time::Duration::from_millis(200));
        }

        // Cleanup — only clear the shared state if it is still ours: on a
        // config reload the next trigger may already have installed its own.
        {
            let mut guard = state();
            if let Some(st) = guard.as_ref() {
                if st.generation == generation {
                    *guard = None;
                }
            }
        }
        let port = self.stop.hook.load(Ordering::Acquire);
        if !port.is_null() {
            unsafe {
                CFMachPortInvalidate(port as *mut c_void);
            }
        }
        let hotkey = self.stop.hotkey.load(Ordering::Acquire);
        if !hotkey.is_null() {
            unsafe {
                UnregisterEventHotKey(hotkey as *mut c_void);
            }
        }
        let handler = self.stop.handler.load(Ordering::Acquire);
        if !handler.is_null() {
            unsafe {
                RemoveEventHandler(handler as *mut c_void);
            }
        }
    }
}

fn register_carbon(combo: &Combo, stop: &Arc<StopState>) {
    // Carbon modifiers differ from CGEventFlags.
    let mut mods: u32 = 0;
    if combo.shift {
        mods |= 512; // shiftMask
    }
    if combo.meta {
        mods |= 256; // cmdMask
    }
    if combo.alt {
        mods |= 2048; // optionMask
    }
    if combo.ctrl {
        mods |= 4096; // controlMask
    }

    let spec = EventTypeSpec {
        event_class: K_EVENT_CLASS_KEYBOARD,
        event_kind: K_EVENT_HOT_KEY_PRESSED,
    };
    let mut handler_ref: *mut c_void = std::ptr::null_mut();
    let status = unsafe {
        InstallEventHandler(
            GetApplicationEventTarget(),
            Some(carbon_handler),
            1,
            &spec,
            std::ptr::null_mut(),
            &mut handler_ref,
        )
    };
    if status != NO_ERR {
        log::error!("tinydict: InstallEventHandler failed: {status}");
        return;
    }
    stop.handler.store(handler_ref as *mut (), Ordering::Release);

    let mut hotkey_ref: *mut c_void = std::ptr::null_mut();
    let status = unsafe {
        RegisterEventHotKey(
            combo.keycode,
            mods,
            EventHotKeyID {
                signature: HOTKEY_SIGNATURE,
                id: HOTKEY_ID,
            },
            GetApplicationEventTarget(),
            1, // kEventHotKeyExclusive
            &mut hotkey_ref,
        )
    };
    if status != NO_ERR {
        log::error!(
            "tinydict: RegisterEventHotKey failed: {status} (key taken? \
             check system shortcuts)"
        );
        return;
    }
    stop.hotkey.store(hotkey_ref as *mut (), Ordering::Release);
    log::info!("tinydict: carbon hotkey registered (vk={:#X})", combo.keycode);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_bit_for_modifiers_and_fn() {
        // Right-side modifiers (the UI's single-key defaults) and Fn/Globe.
        assert_eq!(flag_bit_for_keycode(0x36), Some(0x0010_0010));
        assert_eq!(flag_bit_for_keycode(0x3C), Some(0x0002_0004));
        assert_eq!(flag_bit_for_keycode(0x3D), Some(0x0008_0040));
        assert_eq!(flag_bit_for_keycode(0x3E), Some(0x0004_2000));
        assert_eq!(flag_bit_for_keycode(0x3F), Some(0x0080_0000));
        // Left-side modifiers too.
        assert_eq!(flag_bit_for_keycode(0x37), Some(0x0010_0008));
        assert_eq!(flag_bit_for_keycode(0x38), Some(0x0002_0002));
        assert_eq!(flag_bit_for_keycode(0x3A), Some(0x0008_0020));
        assert_eq!(flag_bit_for_keycode(0x3B), Some(0x0004_0001));
        // Ordinary keys arrive as keyDown/keyUp, not flagsChanged.
        assert_eq!(flag_bit_for_keycode(0x31), None); // Space
        assert_eq!(flag_bit_for_keycode(0x00), None); // A
    }
}
