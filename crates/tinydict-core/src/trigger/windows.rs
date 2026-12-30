//! Windows trigger: WH_KEYBOARD_LL hook (double-tap / hold) with a message pump
//! + RegisterHotKey for combos. All events are pass-through.
//!
//! API cross-checked against the `windows` crate 0.61:
//! - `SetWindowsHookExW(idhook, lpfn, hmod, dwthreadid) -> Result<HHOOK>`
//! - `HOOKPROC = Option<unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT>`
//! - `KBDLLHOOKSTRUCT { vkCode, scanCode, flags, time, dwExtraInfo }`
//! - `RegisterHotKey(Option<HWND>, id, HOT_KEY_MODIFIERS, vk: u32) -> Result<()>`
//! - `GetMessageW(...) -> BOOL(i32)`, `WM_HOTKEY = 786`, `WM_QUIT = 18`.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, LLKHF_UP, MSG,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WM_HOTKEY,
};

use super::{Combo, DoubleTapDetector, StopState, TriggerBinding, TriggerEvent, TriggerInner, TriggerSpec};

/// Hotkey identifier (arbitrary, within the process).
const HOTKEY_ID: i32 = 0x7E11;
const LISTEN_HOTKEY_ID: i32 = 0x7E12;
/// WM_QUIT (winuser.h).
const WM_QUIT: u32 = 18;

/// LL-hook state accessible from the callback (thread_local: the callback
/// is invoked in the context of the thread that installed the hook).
struct OneBinding {
    kind: BindingKindW,
    listen: bool,
    keycode: u32,
    is_down: bool,
    detector: DoubleTapDetector,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingKindW { DoubleTap, Hold, KeyPress }

struct HookState {
    bindings: Vec<OneBinding>,
    on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

unsafe extern "system" fn kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 { return CallNextHookEx(None, code, wp, lp); }
        let kbd = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        HOOK_STATE.with(|s| {
            let mut st = s.borrow_mut();
            let Some(st) = st.as_mut() else { return };
            let up = kbd.flags.contains(LLKHF_UP);
            for b in &mut st.bindings {
                if kbd.vkCode != b.keycode { continue; }
                match b.kind {
                    BindingKindW::Hold => {
                        if up { if b.is_down { b.is_down = false; (st.on_event)(TriggerEvent::HoldEnd); } }
                        else if !b.is_down { b.is_down = true; (st.on_event)(TriggerEvent::HoldStart); }
                    }
                    BindingKindW::KeyPress => {
                        if !up && !b.is_down { b.is_down = true; (st.on_event)(TriggerEvent::ListenToggle); }
                        else if up { b.is_down = false; }
                    }
                    BindingKindW::DoubleTap => {
                        if up { b.is_down = false; }
                        else if !b.is_down {
                            b.is_down = true;
                            if b.detector.on_key_down(std::time::Instant::now()) {
                                (st.on_event)(if b.listen { TriggerEvent::ListenToggle } else { TriggerEvent::DoubleTap });
                            }
                        }
                    }
                }
            }
        });
        CallNextHookEx(None, code, wp, lp)
    }
}

pub struct WindowsTrigger {
    bindings: Vec<TriggerBinding>,
    on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>,
    stop: Arc<StopState>,
}

impl WindowsTrigger {
    pub fn new(bindings: Vec<TriggerBinding>, on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>, stop: Arc<StopState>) -> Self {
        Self {
            bindings,
            on_event,
            stop,
        }
    }
}

/// Stop from [`Trigger::drop`]: unhook, unregister the hotkey, wake up the pump.
pub fn request_stop(state: &StopState) {
    let hook = state.hook.load(Ordering::Acquire);
    if !hook.is_null() {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(hook as *mut _));
        }
        state.hook.store(std::ptr::null_mut(), Ordering::Release);
    }
    let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
    let _ = unsafe { UnregisterHotKey(None, LISTEN_HOTKEY_ID) };
    let tid = state.tid.load(Ordering::Acquire);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

impl TriggerInner for WindowsTrigger {
    fn run(&mut self) {
        let mut hook: Option<HHOOK> = None;
        let tap: Vec<OneBinding> = self.bindings.iter().filter_map(|b| match b.spec {
            TriggerSpec::DoubleTap(dt) => Some(OneBinding { kind: BindingKindW::DoubleTap, listen: b.listen, keycode: dt.keycode, is_down: false, detector: DoubleTapDetector::new(dt.window_ms) }),
            TriggerSpec::Hold { keycode } => Some(OneBinding { kind: BindingKindW::Hold, listen: b.listen, keycode, is_down: false, detector: DoubleTapDetector::new(0) }),
            TriggerSpec::KeyPress { keycode, .. } => Some(OneBinding { kind: BindingKindW::KeyPress, listen: b.listen, keycode, is_down: false, detector: DoubleTapDetector::new(0) }),
            TriggerSpec::Combo(_) => None,
        }).collect();
        if !tap.is_empty() { hook = install_hook(tap, &self.on_event); }
        for b in &self.bindings {
            if let TriggerSpec::Combo(combo) = b.spec { register_combo(&combo, b.listen); }
        }
        if let Some(h) = hook { self.stop.hook.store(h.0 as *mut (), Ordering::Release); }
        self.stop.tid.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
        let mut msg = MSG::default();
        loop {
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 <= 0 { break; }
            unsafe { let _ = TranslateMessage(&msg); DispatchMessageW(&msg); }
            if msg.message == WM_HOTKEY {
                match msg.wParam.0 as i32 {
                    HOTKEY_ID => (self.on_event)(TriggerEvent::Combo),
                    LISTEN_HOTKEY_ID => (self.on_event)(TriggerEvent::ListenToggle),
                    _ => {}
                }
            }
        }
        if let Some(h) = hook { unsafe { let _ = UnhookWindowsHookEx(h); } }
        let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
        let _ = unsafe { UnregisterHotKey(None, LISTEN_HOTKEY_ID) };
        HOOK_STATE.with(|s| *s.borrow_mut() = None);
    }
}

fn install_hook(bindings: Vec<OneBinding>, on_event: &Arc<dyn Fn(TriggerEvent) + Send + Sync>) -> Option<HHOOK> {
    HOOK_STATE.with(|s| {
        *s.borrow_mut() = Some(HookState { bindings, on_event: on_event.clone() });
    });
    match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), None, 0) } {
        Ok(h) => Some(h),
        Err(e) => {
            log::error!("tinydict: SetWindowsHookExW failed: {e}");
            HOOK_STATE.with(|s| *s.borrow_mut() = None);
            None
        }
    }
}

fn combo_modifiers(combo: &Combo) -> HOT_KEY_MODIFIERS {
    let mut mods = 0u32;
    if combo.ctrl {
        mods |= MOD_CONTROL.0;
    }
    if combo.alt {
        mods |= MOD_ALT.0;
    }
    if combo.shift {
        mods |= MOD_SHIFT.0;
    }
    if combo.meta {
        mods |= MOD_WIN.0;
    }
    HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0)
}

fn register_combo(combo: &Combo, listen: bool) {
    let mods = combo_modifiers(combo);
    match unsafe { RegisterHotKey(None, if listen { LISTEN_HOTKEY_ID } else { HOTKEY_ID }, mods, combo.keycode) } {
        Ok(()) => log::info!("tinydict: hotkey registered (vk={:#X})", combo.keycode),
        Err(e) => log::error!("tinydict: RegisterHotKey failed: {e}"),
    }
}