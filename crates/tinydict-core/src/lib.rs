//! TinyDict core: configuration, audio capture, recognition (tinyasr + tinylid),
//! triggers (double-tap / hold / combination), text injection, state machine.
//!
//! The platform-independent part compiles everywhere; platform triggers
//! (WH_KEYBOARD_LL on Windows, CGEventTap on macOS) are wired in via `cfg`.

pub mod asr;
pub mod audio;
pub mod bundle;
pub mod config;
pub mod engine;
pub mod http;
pub mod inject;
pub mod permissions;
pub mod resample;
pub mod trigger;
pub mod wakeword;
pub mod wav;
pub mod wyoming;

pub use config::{Config, TriggerMode};
