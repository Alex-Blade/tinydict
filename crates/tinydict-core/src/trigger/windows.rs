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

use super::{Combo, DoubleTapDetector, StopState, TriggerEvent, TriggerInner, TriggerSpec};

/// Hotkey identifier (arbitrary, within the process).
const HOTKEY_ID: i32 = 0x7E11;
/// WM_QUIT (winuser.h).
const WM_QUIT: u32 = 18;

/// LL-hook state accessible from the callback (thread_local: the callback
/// is invoked in the context of the thread that installed the hook).
struct HookState {
    keycode: u32,
    hold_mode: bool,
    is_down: bool,
    detector: DoubleTapDetector,
    on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

unsafe extern "system" fn kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 {
            return CallNextHookEx(None, code, wp, lp);
        }
        let kbd = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        HOOK_STATE.with(|s| {
            let mut st = s.borrow_mut();
            let Some(st) = st.as_mut() else { return };
            if kbd.vkCode != st.keycode {
                return;
            }
            let up = kbd.flags.contains(LLKHF_UP);
            if st.hold_mode {
                if up {
                    if st.is_down {
                        st.is_down = false;
                        (st.on_event)(TriggerEvent::HoldEnd);
                    }
                } else if !st.is_down {
                    st.is_down = true;
                    (st.on_event)(TriggerEvent::HoldStart);
                }
            } else if up {
                st.is_down = false;
            } else if !st.is_down {
                // Ignore auto-repeat: count only the first press after release.
                st.is_down = true;
                if st.detector.on_key_down(std::time::Instant::now()) {
                    (st.on_event)(TriggerEvent::DoubleTap);
                }
            }
        });
        CallNextHookEx(None, code, wp, lp)
    }
}

pub struct WindowsTrigger {
    spec: TriggerSpec,
    on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>,
    stop: Arc<StopState>,
}

impl WindowsTrigger {
    pub fn new(spec: TriggerSpec, on_event: Arc<dyn Fn(TriggerEvent) + Send + Sync>, stop: Arc<StopState>) -> Self {
        Self {
            spec,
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

        // LL hook for double-tap / hold.
        match self.spec {
            TriggerSpec::DoubleTap(dt) => {
                hook = install_hook(dt.keycode, dt.window_ms, false, &self.on_event);
            }
            TriggerSpec::Hold { keycode } => {
                hook = install_hook(keycode, 0, true, &self.on_event);
            }
            TriggerSpec::Combo(_) => {}
        }

        // Hotkey for combo mode.
        if let TriggerSpec::Combo(combo) = self.spec {
            register_combo(&combo);
        }

        if let Some(h) = hook {
            self.stop.hook.store(h.0 as *mut (), Ordering::Release);
        }
        self.stop
            .tid
            .store(unsafe { GetCurrentThreadId() }, Ordering::Release);

        // Message pump: WM_HOTKEY → Combo; WM_QUIT/error → exit.
        let mut msg = MSG::default();
        loop {
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 <= 0 {
                break; // WM_QUIT (0) or error (-1)
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ID {
                (self.on_event)(TriggerEvent::Combo);
            }
        }

        // Thread cleanup.
        if let Some(h) = hook {
            unsafe {
                let _ = UnhookWindowsHookEx(h);
            }
        }
        let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
        HOOK_STATE.with(|s| *s.borrow_mut() = None);
    }
}

fn install_hook(
    keycode: u32,
    window_ms: u32,
    hold_mode: bool,
    on_event: &Arc<dyn Fn(TriggerEvent) + Send + Sync>,
) -> Option<HHOOK> {
    HOOK_STATE.with(|s| {
        *s.borrow_mut() = Some(HookState {
            keycode,
            hold_mode,
            is_down: false,
            detector: DoubleTapDetector::new(window_ms),
            on_event: on_event.clone(),
        });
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

fn register_combo(combo: &Combo) {
    let mods = combo_modifiers(combo);
    match unsafe { RegisterHotKey(None, HOTKEY_ID, mods, combo.keycode) } {
        Ok(()) => log::info!("tinydict: hotkey registered (vk={:#X})", combo.keycode),
        Err(e) => log::error!("tinydict: RegisterHotKey failed: {e}"),
    }
}