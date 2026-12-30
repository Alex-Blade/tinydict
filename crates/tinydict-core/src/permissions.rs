//! macOS permission requests at startup (not on first use).
//!
//! Three permissions gate the app on macOS:
//! - **Microphone** (TCC): first CoreAudio input open with
//!   `NSMicrophoneUsageDescription` in `Info.plist` shows the prompt;
//!   a short probe stream at startup triggers it before any hotkey.
//! - **Accessibility**: `AXIsProcessTrustedWithOptions` with the prompt
//!   option shows the system alert (async, return value unaffected).
//!   Needed for text injection (synthesized keystrokes).
//! - **Input Monitoring**: `IOHIDRequestAccess(kIOHIDRequestTypeListenEvent)`
//!   prompts / re-checks the toggle that gates `CGEventTapCreate`.
//!
//! All three are requested once, from the engine worker thread, before
//! the trigger is installed. Denials are logged (the trigger already
//! retries `CGEventTapCreate` every 2 s, and a denied mic is surfaced
//! as a silence error on the first recording). On other platforms this
//! module is a no-op.

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;

    // ------------------------------------------------------------------
    // CoreFoundation (dictionary for the AX prompt option)
    // ------------------------------------------------------------------
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryCreateMutable(
            allocator: *const c_void,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *mut c_void;
        fn CFDictionarySetValue(dict: *mut c_void, key: *const c_void, value: *const c_void);
        fn CFStringCreateWithCString(
            allocator: *const c_void,
            c_str: *const std::ffi::c_char,
            encoding: u32,
        ) -> *mut c_void;
        fn CFRelease(cf: *const c_void);
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: *const c_void;
        static kCFTypeDictionaryValueCallBacks: *const c_void;
    }
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    // ------------------------------------------------------------------
    // ApplicationServices: AXIsProcessTrustedWithOptions
    // ------------------------------------------------------------------
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }

    // ------------------------------------------------------------------
    // IOKit: Input Monitoring (IOHIDRequestAccess / IOHIDCheckAccess)
    // ------------------------------------------------------------------
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOHIDCheckAccess(request_type: u32) -> u32;
        fn IOHIDRequestAccess(request_type: u32) -> bool;
    }
    const K_IOHID_REQUEST_TYPE_LISTEN_EVENT: u32 = 1;
    const K_IOHID_ACCESS_TYPE_GRANTED: u32 = 0;
    const K_IOHID_ACCESS_TYPE_DENIED: u32 = 1;
    const K_IOHID_ACCESS_TYPE_UNKNOWN: u32 = 2;

    fn request_accessibility() {
        unsafe {
            let dict = CFDictionaryCreateMutable(
                std::ptr::null(),
                1,
                &kCFTypeDictionaryKeyCallBacks as *const _ as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const _ as *const c_void,
            );
            if dict.is_null() {
                log::warn!("tinydict: permissions: CFDictionaryCreateMutable failed");
                return;
            }
            // kAXTrustedCheckOptionPrompt (CFString, "AXTrustedCheckOptionPrompt")
            // → kCFBooleanTrue. The constant is declared in AXCoreTypes.h but
            // not reliably exported as a symbol, so build the string directly.
            let key = CFStringCreateWithCString(
                std::ptr::null(),
                b"AXTrustedCheckOptionPrompt\0".as_ptr() as *const std::ffi::c_char,
                K_CF_STRING_ENCODING_UTF8,
            );
            if key.is_null() {
                CFRelease(dict);
                log::warn!("tinydict: permissions: CFStringCreateWithCString failed");
                return;
            }
            CFDictionarySetValue(dict, key, kCFBooleanTrue);
            CFRelease(key);
            let trusted = AXIsProcessTrustedWithOptions(dict as *const c_void);
            CFRelease(dict);
            if trusted {
                log::info!("tinydict: permissions: Accessibility already granted");
            } else {
                log::warn!(
                    "tinydict: permissions: Accessibility not granted — system \
                     prompt shown; if it was denied, enable TinyDict in \
                     System Settings → Privacy & Security → Accessibility"
                );
            }
        }
    }

    fn request_input_monitoring() {
        let before = unsafe { IOHIDCheckAccess(K_IOHID_REQUEST_TYPE_LISTEN_EVENT) };
        // IOHIDRequestAccess prompts when the status is undecided and
        // returns immediately when it is already determined.
        let granted = unsafe { IOHIDRequestAccess(K_IOHID_REQUEST_TYPE_LISTEN_EVENT) };
        match before {
            K_IOHID_ACCESS_TYPE_GRANTED => {
                log::info!("tinydict: permissions: Input Monitoring granted");
            }
            K_IOHID_ACCESS_TYPE_DENIED => {
                log::warn!(
                    "tinydict: permissions: Input Monitoring denied — enable \
                     TinyDict in System Settings → Privacy & Security → \
                     Input Monitoring (the trigger retries every 2 s)"
                );
            }
            K_IOHID_ACCESS_TYPE_UNKNOWN => {
                if granted {
                    log::info!("tinydict: permissions: Input Monitoring granted");
                } else {
                    log::warn!(
                        "tinydict: permissions: Input Monitoring request not \
                         granted — enable TinyDict in System Settings → \
                         Privacy & Security → Input Monitoring"
                    );
                }
            }
            _ => log::warn!(
                "tinydict: permissions: Input Monitoring status={before} (granted={granted})"
            ),
        }
    }

    /// Request every macOS permission once, at startup.
    pub fn request_all_at_startup(mic_device: Option<&str>) {
        request_accessibility();
        request_input_monitoring();
        // Microphone: a brief probe stream triggers the TCC prompt
        // (NSMicrophoneUsageDescription in Info.plist) before any hotkey.
        match crate::audio::probe_microphone(mic_device) {
            Ok(()) => log::info!("tinydict: permissions: microphone probe OK"),
            Err(e) => log::warn!(
                "tinydict: permissions: microphone probe failed: {e} — if the \
                 prompt was denied, enable TinyDict in System Settings → \
                 Privacy & Security → Microphone"
            ),
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::request_all_at_startup;

#[cfg(not(target_os = "macos"))]
pub fn request_all_at_startup(_mic_device: Option<&str>) {}
