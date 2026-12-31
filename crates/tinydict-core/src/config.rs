//! TinyDict configuration (JSON in the config dir, hot reload).
//!
//! Schema (see tinydict-plan.md):
//! ```jsonc
//! {
//!   "trigger": {
//!     "mode": "doubletap",          // doubletap | hold | combo
//!     "doubleTapKey": "RControl",   // Win; macOS: "RCommand"
//!     "combo": "Ctrl+Alt+Space",    // for mode=combo
//!     "holdKey": "RControl"         // for mode=hold
//!   },
//!   "maxRecordSec": 120,            // 10..=600
//!   "language": "auto",             // auto | en | ru | uk
//!   "injection": "type",            // type | paste
//!   "micDevice": "default",         // "default" or a device name
//!   "autostart": false,
//!   "verbose": false,               // verbose logging (default: only warn/error)
//!   "wakeWord": {                   // voice-activation mode (on-demand)
//!     "phrase": "hey dict",         // activation phrase (any script)
//!     "stopPhrase": "",             // stop phrase; empty = same as phrase
//!     "stopByVoice": false,         // stop recording by voice
//!     "phonetic": true,             // espeak-ng IPA matching across languages
//!     "lang": ""                    // session language; empty = by phrase script
//!   },
//!   "deleteWords": {               // voice command "delete m words"
//!     "enabled": false,            // off by default (destructive)
//!     "template": "delete {n} words", // exactly one {n} placeholder
//!     "maxWords": 20,
//!     "keyCombo": "",              // empty = platform default (macOS: Alt+Backspace; Win/Linux: Ctrl+Backspace)
//!     "fallbackCombo": null        // only if the primary combo fails to send
//!   }
//! }
//! ```

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::trigger::{Combo, DoubleTapConfig, TriggerSpec};

/// Trigger mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TriggerMode {
    #[default]
    Doubletap,
    Hold,
    Combo,
}

/// Recognition language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Auto,
    En,
    Ru,
    Uk,
}

impl Language {
    /// Language code for tinyasr (`None` for auto — determined by tinylid).
    pub fn code(self) -> Option<&'static str> {
        match self {
            Language::Auto => None,
            Language::En => Some("en"),
            Language::Ru => Some("ru"),
            Language::Uk => Some("uk"),
        }
    }
}

/// Text injection method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Injection {
    #[default]
    Type,
    Paste,
}

/// Trigger settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerConfig {
    pub mode: TriggerMode,
    /// Double-tap key name: "RControl" (Win) / "RCommand" (macOS), etc.
    #[serde(rename = "doubleTapKey")]
    pub double_tap_key: String,
    /// Combination for mode=combo, e.g. "Ctrl+Alt+Space".
    pub combo: Option<String>,
    /// Hold-to-talk key name.
    #[serde(rename = "holdKey")]
    pub hold_key: String,
}

/// Wake-word ("activation word") settings — the voice-activation mode.
///
/// The mode is on-demand (tray / settings toggle): while active, the app
/// listens continuously for [`WakeWordConfig::phrase`]; on a match it starts
/// recording. Optionally ([`WakeWordConfig::stop_by_voice`]) recording ends
/// when the stop phrase is heard.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeWordConfig {
    /// Activation phrase, in any script (en/ru/uk recognition; phonetic
    /// matching normalizes across languages).
    pub phrase: String,
    /// Stop phrase for stop-by-voice; empty → same as `phrase`.
    #[serde(rename = "stopPhrase")]
    pub stop_phrase: String,
    /// End recording when the stop phrase is heard (in addition to the hotkey).
    #[serde(rename = "stopByVoice")]
    pub stop_by_voice: bool,
    /// Phonetic (espeak-ng IPA) matching layer: the phrase matches across
    /// scripts/languages ("дикт" ↔ "dict").
    pub phonetic: bool,
    /// Recognition language for the listening session; empty → estimated
    /// from the phrase's script (Latin → en, Cyrillic → ru+uk, mixed → all).
    pub lang: String,
    /// Languages excluded from the listening/stop sessions (CPU optimisation):
    /// a multi-language session runs one pass per language, so dropping one
    /// (e.g. `"uk"`) halves the work. Empty = every model language enabled.
    #[serde(rename = "disabledLangs", default)]
    pub disabled_langs: Vec<String>,
    /// Optional key or key combination that toggles listening mode on/off,
    /// independent of the recording trigger. Either a single key name
    /// (e.g. `"F9"`) or a combination string (e.g. `"Ctrl+Alt+L"`).
    /// `None`/empty = no hotkey, use the tray menu / settings button.
    #[serde(rename = "listenTrigger", default)]
    pub listen_trigger: Option<String>,
}

impl Default for WakeWordConfig {
    fn default() -> Self {
        Self {
            phrase: "hey dict".to_string(),
            stop_phrase: String::new(),
            stop_by_voice: false,
            phonetic: true,
            lang: String::new(),
            disabled_langs: Vec::new(),
            listen_trigger: None,
        }
    }
}

impl WakeWordConfig {
    /// The effective stop phrase (falls back to the activation phrase).
    pub fn effective_stop_phrase(&self) -> String {
        let stop = self.stop_phrase.trim();
        if stop.is_empty() {
            self.phrase.trim().to_string()
        } else {
            stop.to_string()
        }
    }
}

/// Voice command "delete m words" settings.
///
/// Works in both modes: in Listening it fires immediately on a committed
/// utterance; in hotkey mode it fires after ASR when the whole transcript is
/// the command. Top-level (not under `wakeWord`) because the hotkey path does
/// not need wake-word mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeleteWordsConfig {
    /// Off by default: deletion is destructive and irreversible.
    pub enabled: bool,
    /// Template with exactly one `{n}` placeholder for the word count,
    /// e.g. `"delete {n} words"` / `"удали {n} слов"`. The count is a number
    /// word (en/ru/uk, 1–20) or digits.
    pub template: String,
    /// Upper bound for the count (clamped to 1..=100).
    #[serde(rename = "maxWords")]
    pub max_words: usize,
    /// Key combination for deleting one word, e.g. `"Ctrl+Backspace"`.
    /// Empty → platform default: `Alt+Backspace` on macOS, `Ctrl+Backspace`
    /// on Windows/Linux (Alt+Backspace is not standard there).
    #[serde(rename = "keyCombo")]
    pub key_combo: String,
    /// Optional alternative combination, used only when sending the primary
    /// combination fails. There is no feedback whether an app deleted a word,
    /// so a "did not work" fallback cannot be detected automatically.
    #[serde(rename = "fallbackCombo", default)]
    pub fallback_combo: Option<String>,
}

impl Default for DeleteWordsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            template: "delete {n} words".to_string(),
            max_words: 20,
            key_combo: String::new(),
            fallback_combo: None,
        }
    }
}

impl DeleteWordsConfig {
    /// Primary deletion combination: the explicit `keyCombo` when set,
    /// otherwise the platform default. The main key must be Backspace
    /// (delete backward); other keys are rejected.
    pub fn combo(&self) -> Result<Combo, String> {
        if self.key_combo.trim().is_empty() {
            return parse_combo(default_delete_words_combo_str())
                .ok_or_else(|| "platform default delete-words combo is unparseable".to_string());
        }
        parse_delete_words_combo(&self.key_combo)
    }

    /// Fallback combination when configured and valid; `None` otherwise.
    pub fn fallback_combo(&self) -> Option<Combo> {
        let raw = self.fallback_combo.as_deref()?;
        if raw.trim().is_empty() {
            return None;
        }
        parse_delete_words_combo(raw).ok()
    }
}

/// Platform default for deleting one word backward. macOS apps delete a word
/// with Option+Delete; Windows/Linux editors use Ctrl+Backspace.
fn default_delete_words_combo_str() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Alt+Backspace"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Ctrl+Backspace"
    }
}

/// Parse a delete-words combination: a valid combo whose main key is
/// Backspace (deleting forward with Delete would remove the wrong words).
fn parse_delete_words_combo(s: &str) -> Result<Combo, String> {
    validate_combo(s)?;
    let combo = parse_combo(s).ok_or_else(|| format!("cannot parse combo: {s}"))?;
    if combo.keycode != keys::BACKSPACE {
        return Err(format!(
            "delete-words combo must end with Backspace, got: {s}"
        ));
    }
    Ok(combo)
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            mode: default_trigger_mode(),
            double_tap_key: default_rare_key().to_string(),
            combo: Some("Ctrl+Alt+Space".to_string()),
            hold_key: default_rare_key().to_string(),
        }
    }
}

/// Default trigger mode. On macOS it is `Hold`, not `Doubletap`: a single
/// press/hold of RCommand never triggers system Dictation, whereas a
/// double-tap of Fn/Command/Control is a built-in Dictation shortcut
/// preset (see the rejection in `trigger_spec`).
fn default_trigger_mode() -> TriggerMode {
    #[cfg(target_os = "macos")]
    {
        TriggerMode::Hold
    }
    #[cfg(not(target_os = "macos"))]
    {
        TriggerMode::Doubletap
    }
}

/// Default rare key: Right Ctrl (Win) / right Cmd (macOS).
fn default_rare_key() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "RCommand"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "RControl"
    }
}

/// The whole configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub trigger: TriggerConfig,
    #[serde(rename = "maxRecordSec")]
    pub max_record_sec: u32,
    pub language: Language,
    pub injection: Injection,
    /// "default" or a device name (as in the microphone list).
    #[serde(rename = "micDevice")]
    pub mic_device: String,
    pub autostart: bool,
    /// Verbose logging: `false` (default) keeps only warn/error in the log
    /// file; `true` enables info/debug. Applied live via `set_max_level`.
    /// Logs rotate daily and only the current day's file is kept.
    #[serde(default)]
    pub verbose: bool,
    /// Wake-word (voice activation) mode settings.
    #[serde(rename = "wakeWord")]
    pub wake_word: WakeWordConfig,
    /// Voice command "delete m words" settings.
    #[serde(rename = "deleteWords")]
    pub delete_words: DeleteWordsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            trigger: TriggerConfig::default(),
            max_record_sec: 120,
            language: Language::Auto,
            injection: Injection::Type,
            mic_device: "default".to_string(),
            autostart: false,
            verbose: false,
            wake_word: WakeWordConfig::default(),
            delete_words: DeleteWordsConfig::default(),
        }
    }
}

impl Config {
    /// Reads the config; if the file is missing — the default config (no write).
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| format!("config read: {e}"))?;
        let mut cfg: Config =
            serde_json::from_str(&raw).map_err(|e| format!("config parse: {e}"))?;
        cfg.validate();
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("config dir: {e}"))?;
        }
        let raw = serde_json::to_string_pretty(self).map_err(|e| format!("config write: {e}"))?;
        std::fs::write(path, raw).map_err(|e| format!("config write: {e}"))
    }

    /// Clamps values to allowed ranges (maxRecordSec 10..=600).
    pub fn validate(&mut self) {
        self.max_record_sec = self.max_record_sec.clamp(10, 600);
        if self.mic_device.trim().is_empty() {
            self.mic_device = "default".to_string();
        }
        self.wake_word.phrase = self.wake_word.phrase.trim().to_string();
        self.wake_word.stop_phrase = self.wake_word.stop_phrase.trim().to_string();
        if let Some(v) = &mut self.wake_word.listen_trigger {
            let v = v.trim().to_string();
            if v.is_empty() {
                self.wake_word.listen_trigger = None;
            } else {
                self.wake_word.listen_trigger = Some(v);
            }
        }
        self.delete_words.template = self.delete_words.template.trim().to_string();
        self.delete_words.key_combo = self.delete_words.key_combo.trim().to_string();
        if let Some(v) = &mut self.delete_words.fallback_combo {
            let v = v.trim().to_string();
            if v.is_empty() {
                self.delete_words.fallback_combo = None;
            } else {
                self.delete_words.fallback_combo = Some(v);
            }
        }
        // 0 means "not set" → the default; otherwise clamp to the sane range.
        self.delete_words.max_words = if self.delete_words.max_words == 0 {
            20
        } else {
            self.delete_words.max_words.clamp(1, 100)
        };
    }

    /// Listening-mode hotkey as a trigger spec, if configured.
    ///
    /// A string containing `+` is parsed as a combination (validated);
    /// otherwise it is a single key — a clean press toggles listening.
    /// `None` (unset/empty) means no hotkey. `Err` describes the bad value.
    pub fn listen_trigger_spec(&self) -> Result<Option<TriggerSpec>, String> {
        let Some(raw) = self
            .wake_word
            .listen_trigger
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        if raw.contains('+') {
            validate_combo(raw)?;
            let combo =
                parse_combo(raw).ok_or_else(|| format!("cannot parse listenTrigger: {raw}"))?;
            return Ok(Some(TriggerSpec::Combo(combo)));
        }
        let code = key_name_to_code(raw)
            .ok_or_else(|| format!("unknown listenTrigger key: {raw}"))?;
        Ok(Some(TriggerSpec::KeyPress {
            keycode: code,
            flags_based: is_flags_based_key(code),
        }))
    }

    /// Trigger spec for the hook layer.
    ///
    /// Errors (unknown key name, etc.) → `Err` with a description;
    /// the caller (engine) logs it and falls back to the default.
    pub fn trigger_spec(&self) -> Result<TriggerSpec, String> {
        match self.trigger.mode {
            TriggerMode::Doubletap => {
                let code = key_name_to_code(&self.trigger.double_tap_key).ok_or_else(|| {
                    format!("unknown doubleTapKey: {}", self.trigger.double_tap_key)
                })?;
                // macOS: double-tapping Fn/Globe, either Command or either
                // Control is a built-in system Dictation shortcut preset
                // (System Settings → Keyboard → Dictation). A listen-only
                // CGEventTap cannot suppress it, so reject the key
                // instead of installing a trigger that fights the OS.
                // Hold / combo on the same keys are fine:
                // Dictation needs a *double* press. The engine falls back
                // to the default (Hold on RCommand) and reports the error.
                #[cfg(target_os = "macos")]
                if matches!(code, 0x36 | 0x37 | 0x3B | 0x3E | 0x3F) {
                    return Err(format!(
                        "doubleTapKey '{}' conflicts with macOS system Dictation \
                         (Fn/Command/Control double-tap) — use Hold or a combination",
                        self.trigger.double_tap_key
                    ));
                }
                Ok(TriggerSpec::DoubleTap(DoubleTapConfig {
                    keycode: code,
                    window_ms: 350,
                    flags_based: is_flags_based_key(code),
                }))
            }
            TriggerMode::Hold => {
                let code = key_name_to_code(&self.trigger.hold_key)
                    .ok_or_else(|| format!("unknown holdKey: {}", self.trigger.hold_key))?;
                Ok(TriggerSpec::Hold { keycode: code })
            }
            TriggerMode::Combo => {
                let combo_str = self
                    .trigger
                    .combo
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("combo mode requires trigger.combo")?;
                validate_combo(combo_str)?;
                let combo =
                    parse_combo(combo_str).ok_or_else(|| format!("cannot parse combo: {combo_str}"))?;
                Ok(TriggerSpec::Combo(combo))
            }
        }
    }
}

/// Keys that arrive as flagsChanged (Fn/Globe on macOS).
fn is_flags_based_key(code: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        code == keys::FN
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = code;
        false
    }
}

// ---------------------------------------------------------------------------
// Key names → platform codes
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod keys {
    // kVK_* from HIToolbox/Events.h (MacOSX SDK).
    pub const A: u32 = 0x00;
    pub const S: u32 = 0x01;
    pub const D: u32 = 0x02;
    pub const F: u32 = 0x03;
    pub const H: u32 = 0x04;
    pub const G: u32 = 0x05;
    pub const Z: u32 = 0x06;
    pub const X: u32 = 0x07;
    pub const C: u32 = 0x08;
    pub const V: u32 = 0x09;
    pub const B: u32 = 0x0B;
    pub const Q: u32 = 0x0C;
    pub const W: u32 = 0x0D;
    pub const E: u32 = 0x0E;
    pub const R: u32 = 0x0F;
    pub const Y: u32 = 0x10;
    pub const T: u32 = 0x11;
    pub const D1: u32 = 0x12;
    pub const D2: u32 = 0x13;
    pub const D3: u32 = 0x14;
    pub const D4: u32 = 0x15;
    pub const D6: u32 = 0x16;
    pub const D5: u32 = 0x17;
    pub const EQUAL: u32 = 0x18;
    pub const D9: u32 = 0x19;
    pub const D7: u32 = 0x1A;
    pub const MINUS: u32 = 0x1B;
    pub const D8: u32 = 0x1C;
    pub const D0: u32 = 0x1D;
    pub const RBRACKET: u32 = 0x1E;
    pub const O: u32 = 0x1F;
    pub const U: u32 = 0x20;
    pub const LBRACKET: u32 = 0x21;
    pub const I: u32 = 0x22;
    pub const P: u32 = 0x23;
    pub const RETURN: u32 = 0x24;
    pub const L: u32 = 0x25;
    pub const J: u32 = 0x26;
    pub const QUOTE: u32 = 0x27;
    pub const K: u32 = 0x28;
    pub const SEMICOLON: u32 = 0x29;
    pub const BACKSLASH: u32 = 0x2A;
    pub const COMMA: u32 = 0x2B;
    pub const SLASH: u32 = 0x2C;
    pub const N: u32 = 0x2D;
    pub const M: u32 = 0x2E;
    pub const PERIOD: u32 = 0x2F;
    pub const TAB: u32 = 0x30;
    pub const SPACE: u32 = 0x31;
    pub const GRAVE: u32 = 0x32;
    pub const BACKSPACE: u32 = 0x33;
    pub const ESCAPE: u32 = 0x35;
    pub const RIGHT_COMMAND: u32 = 0x36;
    pub const RIGHT_SHIFT: u32 = 0x3C;
    pub const RIGHT_OPTION: u32 = 0x3D;
    pub const RIGHT_CONTROL: u32 = 0x3E;
    pub const FN: u32 = 0x3F;
    pub const F5: u32 = 0x60;
    pub const F6: u32 = 0x61;
    pub const F7: u32 = 0x62;
    pub const F3: u32 = 0x63;
    pub const F8: u32 = 0x64;
    pub const F9: u32 = 0x65;
    pub const F11: u32 = 0x67;
    pub const F10: u32 = 0x6D;
    pub const F12: u32 = 0x6F;
    pub const FORWARD_DELETE: u32 = 0x75;
    pub const F4: u32 = 0x76;
    pub const F2: u32 = 0x78;
    pub const F1: u32 = 0x7A;
}

// Virtual key codes (winuser.h). On platforms that are neither Windows nor
// macOS they are used as a "common" name table (the codes are meaningless,
// the trigger there is a noop, but the config spec is built and validated
// identically everywhere).
#[cfg(not(target_os = "macos"))]
mod keys {
    pub const BACKSPACE: u32 = 0x08;
    pub const TAB: u32 = 0x09;
    pub const RETURN: u32 = 0x0D;
    pub const ESCAPE: u32 = 0x1B;
    pub const SPACE: u32 = 0x20;
    pub const DELETE: u32 = 0x2E;
    pub const RWIN: u32 = 0x5C;
    pub const RSHIFT: u32 = 0xA1;
    pub const RCONTROL: u32 = 0xA3;
    pub const RMENU: u32 = 0xA5;
    pub const OEM_1: u32 = 0xBA; // ; :
    pub const OEM_PLUS: u32 = 0xBB; // = +
    pub const OEM_COMMA: u32 = 0xBC;
    pub const OEM_MINUS: u32 = 0xBD;
    pub const OEM_PERIOD: u32 = 0xBE;
    pub const OEM_2: u32 = 0xBF; // / ?
    pub const OEM_3: u32 = 0xC0; // ~
    pub const OEM_4: u32 = 0xDB; // [ {
    pub const OEM_5: u32 = 0xDC; // \ |
    pub const OEM_6: u32 = 0xDD; // ] }
    pub const OEM_7: u32 = 0xDE; // ' "
    pub const F1: u32 = 0x70; // ... F12 = 0x7B
}

/// Key name → platform code (VK on Windows, CGKeyCode on macOS).
///
/// Understands: RControl, RCommand/RCmd, ROption/RAlt, RShift, RWin, Fn/Globe,
/// letters, digits, Space, Enter/Return, Tab, Escape, Backspace, Delete,
/// F1–F12, punctuation (Minus, Equal, BracketLeft, BracketRight, Semicolon,
/// Quote, Comma, Period, Slash, Backslash, Grave).
pub fn key_name_to_code(name: &str) -> Option<u32> {
    let lower = name.trim().to_ascii_lowercase();
    #[cfg(target_os = "macos")]
    {
        use keys::*;
        let code = match lower.as_str() {
            "rcontrol" => RIGHT_CONTROL,
            "rcommand" | "rcmd" => RIGHT_COMMAND,
            "roption" | "raltr" | "ralt" => RIGHT_OPTION,
            "rshift" => RIGHT_SHIFT,
            "fn" | "globe" => FN,
            _ => combo_key_code(&lower)?,
        };
        Some(code)
    }
    #[cfg(not(target_os = "macos"))]
    {
        use keys::*;
        let code = match lower.as_str() {
            "rcontrol" => RCONTROL,
            "rwin" => RWIN,
            "raltr" | "ralt" | "romenu" => RMENU,
            "rshift" => RSHIFT,
            "fn" | "globe" => return None, // no analogue on Windows
            _ => combo_key_code(&lower)?,
        };
        Some(code)
    }
}

/// Key code for a combination (the common part of names for double-tap and combo).
fn combo_key_code(name: &str) -> Option<u32> {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() == 1 {
        let ch = chars[0];
        #[cfg(not(target_os = "macos"))]
        {
            if ch.is_ascii_alphabetic() {
                return Some(0x41 + (ch as u32 - 'a' as u32));
            }
            if ch.is_ascii_digit() {
                return Some(0x30 + (ch as u32 - '0' as u32));
            }
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            let code = match ch {
                'a' => keys::A,
                's' => keys::S,
                'd' => keys::D,
                'f' => keys::F,
                'h' => keys::H,
                'g' => keys::G,
                'z' => keys::Z,
                'x' => keys::X,
                'c' => keys::C,
                'v' => keys::V,
                'b' => keys::B,
                'q' => keys::Q,
                'w' => keys::W,
                'e' => keys::E,
                'r' => keys::R,
                'y' => keys::Y,
                't' => keys::T,
                '1' => keys::D1,
                '2' => keys::D2,
                '3' => keys::D3,
                '4' => keys::D4,
                '6' => keys::D6,
                '5' => keys::D5,
                '9' => keys::D9,
                '7' => keys::D7,
                '8' => keys::D8,
                '0' => keys::D0,
                ']' => keys::RBRACKET,
                'o' => keys::O,
                'u' => keys::U,
                '[' => keys::LBRACKET,
                'i' => keys::I,
                'p' => keys::P,
                'l' => keys::L,
                'j' => keys::J,
                '\'' => keys::QUOTE,
                'k' => keys::K,
                ';' => keys::SEMICOLON,
                '\\' => keys::BACKSLASH,
                ',' => keys::COMMA,
                '/' => keys::SLASH,
                'n' => keys::N,
                'm' => keys::M,
                '.' => keys::PERIOD,
                '`' => keys::GRAVE,
                '-' => keys::MINUS,
                '=' => keys::EQUAL,
                _ => return None,
            };
            return Some(code);
        }
    }
    #[cfg(target_os = "macos")]
    {
        use keys::*;
        Some(match name {
            "space" => SPACE,
            "enter" | "return" => RETURN,
            "tab" => TAB,
            "escape" | "esc" => ESCAPE,
            "backspace" => BACKSPACE,
            "delete" | "forwarddelete" => FORWARD_DELETE,
            "minus" => MINUS,
            "equal" => EQUAL,
            "bracketleft" => LBRACKET,
            "bracketright" => RBRACKET,
            "semicolon" => SEMICOLON,
            "quote" => QUOTE,
            "comma" => COMMA,
            "period" => PERIOD,
            "slash" => SLASH,
            "backslash" => BACKSLASH,
            "grave" => GRAVE,
            "f1" => F1,
            "f2" => F2,
            "f3" => F3,
            "f4" => F4,
            "f5" => F5,
            "f6" => F6,
            "f7" => F7,
            "f8" => F8,
            "f9" => F9,
            "f10" => F10,
            "f11" => F11,
            "f12" => F12,
            _ => return None,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        use keys::*;
        Some(match name {
            "space" => SPACE,
            "enter" | "return" => RETURN,
            "tab" => TAB,
            "escape" | "esc" => ESCAPE,
            "backspace" => BACKSPACE,
            "delete" => DELETE,
            "minus" => OEM_MINUS,
            "equal" => OEM_PLUS,
            "bracketleft" => OEM_4,
            "bracketright" => OEM_6,
            "semicolon" => OEM_1,
            "quote" => OEM_7,
            "comma" => OEM_COMMA,
            "period" => OEM_PERIOD,
            "slash" => OEM_2,
            "backslash" => OEM_5,
            "grave" => OEM_3,
            "f1" => F1,
            "f2" => F1 + 1,
            "f3" => F1 + 2,
            "f4" => F1 + 3,
            "f5" => F1 + 4,
            "f6" => F1 + 5,
            "f7" => F1 + 6,
            "f8" => F1 + 7,
            "f9" => F1 + 8,
            "f10" => F1 + 9,
            "f11" => F1 + 10,
            "f12" => F1 + 11,
            _ => return None,
        })
    }
}

/// Parsing a combination string like "Ctrl+Alt+Space".
///
/// Modifiers: Ctrl/Control, Alt/Option, Shift, Win/Cmd/Command/Meta/Super.
/// The key — any name from [`key_name_to_code`].
pub fn parse_combo(s: &str) -> Option<Combo> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;
    let mut key_name: Option<String> = None;
    for part in s.split('+') {
        let p = part.trim();
        if p.is_empty() {
            return None;
        }
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" | "option" => alt = true,
            "shift" => shift = true,
            "win" | "cmd" | "command" | "meta" | "super" => meta = true,
            _ => {
                if key_name.is_some() {
                    return None; // more than one "key"
                }
                key_name = Some(p.to_string());
            }
        }
    }
    let key_name = key_name?;
    let keycode = key_name_to_code(&key_name)?;
    Some(Combo {
        ctrl,
        alt,
        shift,
        meta,
        keycode,
    })
}

/// Checks that the combination is valid and not taken by the system.
///
/// Rejects: empty, without a modifier, system-reserved
/// (Alt+Space on Windows, Cmd+Space / Cmd+Shift+Space on macOS).
pub fn validate_combo(s: &str) -> Result<(), String> {
    let combo = parse_combo(s).ok_or_else(|| format!("cannot parse combo: {s}"))?;
    if !combo.ctrl && !combo.alt && !combo.shift && !combo.meta {
        return Err("combo must have at least one modifier".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        // Alt+Space — the window system menu.
        if combo.alt && !combo.ctrl && !combo.shift && !combo.meta && combo.keycode == keys::SPACE {
            return Err("Alt+Space is reserved by Windows".to_string());
        }
    }
    #[cfg(target_os = "macos")]
    {
        use keys::SPACE;
        // Cmd+Space — Spotlight; Cmd+Shift+Space — switching input sources.
        if combo.meta && combo.keycode == SPACE {
            if combo.shift {
                return Err("Cmd+Shift+Space is reserved by macOS (input source)".to_string());
            }
            return Err("Cmd+Space is reserved by macOS (Spotlight)".to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrip() {
        let cfg = Config::default();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.max_record_sec, 120);
        assert_eq!(back.language, Language::Auto);
        assert_eq!(back.injection, Injection::Type);
        assert!(!back.autostart);
        assert!(!back.verbose);
        // Old config files without the field default to quiet logging.
        let legacy: Config = serde_json::from_str(r#"{"language": "en"}"#).unwrap();
        assert!(!legacy.verbose);
        assert_eq!(back.trigger.mode, default_trigger_mode());
        assert_eq!(back.wake_word.phrase, "hey dict");
        assert!(back.wake_word.phonetic);
        assert!(!back.wake_word.stop_by_voice);
    }

    #[test]
    fn wake_word_config_roundtrip_and_defaults() {
        let raw = r#"{
            "wakeWord": {
                "phrase": "hey дикт",
                "stopPhrase": "stop",
                "stopByVoice": true,
                "phonetic": false
            }
        }"#;
        let cfg: Config = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.wake_word.phrase, "hey дикт");
        assert_eq!(cfg.wake_word.effective_stop_phrase(), "stop");
        assert!(cfg.wake_word.stop_by_voice);
        assert!(!cfg.wake_word.phonetic);
        // Empty stop phrase → falls back to the activation phrase.
        let mut cfg2: Config = serde_json::from_str(r#"{"wakeWord": {"phrase": " hey dict "}}"#).unwrap();
        cfg2.validate();
        assert_eq!(cfg2.wake_word.phrase, "hey dict");
        assert_eq!(cfg2.wake_word.effective_stop_phrase(), "hey dict");
    }

    #[test]
    fn delete_words_defaults_and_roundtrip() {
        let cfg = Config::default();
        assert!(!cfg.delete_words.enabled);
        assert_eq!(cfg.delete_words.template, "delete {n} words");
        assert_eq!(cfg.delete_words.max_words, 20);
        assert_eq!(cfg.delete_words.key_combo, "");
        assert_eq!(cfg.delete_words.fallback_combo, None);
        // Legacy configs without the section default it.
        let legacy: Config = serde_json::from_str(r#"{"language": "en"}"#).unwrap();
        assert!(!legacy.delete_words.enabled);

        let raw = r#"{"deleteWords": {"enabled": true, "template": "удали {n} слов", "maxWords": 5, "keyCombo": "Alt+Backspace", "fallbackCombo": "Ctrl+Backspace"}}"#;
        let cfg: Config = serde_json::from_str(raw).unwrap();
        assert!(cfg.delete_words.enabled);
        assert_eq!(cfg.delete_words.template, "удали {n} слов");
        assert_eq!(cfg.delete_words.max_words, 5);
        assert_eq!(cfg.delete_words.key_combo, "Alt+Backspace");
        assert_eq!(
            cfg.delete_words.fallback_combo.as_deref(),
            Some("Ctrl+Backspace")
        );
    }

    #[test]
    fn delete_words_validate_clamps_max() {
        let mut cfg = Config::default();
        cfg.delete_words.max_words = 0;
        cfg.validate();
        assert_eq!(cfg.delete_words.max_words, 20);
        cfg.delete_words.max_words = 200;
        cfg.validate();
        assert_eq!(cfg.delete_words.max_words, 100);
        cfg.delete_words.max_words = 7;
        cfg.validate();
        assert_eq!(cfg.delete_words.max_words, 7);
    }

    #[test]
    fn delete_words_combo_platform_default_and_override() {
        let cfg = Config::default();
        let c = cfg.delete_words.combo().unwrap();
        assert_eq!(c.keycode, keys::BACKSPACE);
        #[cfg(target_os = "macos")]
        assert!(c.alt && !c.ctrl);
        #[cfg(not(target_os = "macos"))]
        assert!(c.ctrl && !c.alt);

        let mut cfg = Config::default();
        cfg.delete_words.key_combo = "Alt+Backspace".to_string();
        let c = cfg.delete_words.combo().unwrap();
        assert!(c.alt && !c.ctrl);
        // Main key other than Backspace → rejected (forward delete is wrong).
        cfg.delete_words.key_combo = "Ctrl+Delete".to_string();
        assert!(cfg.delete_words.combo().is_err());
        // No modifier → rejected by validate_combo.
        cfg.delete_words.key_combo = "Backspace".to_string();
        assert!(cfg.delete_words.combo().is_err());
        // Fallback: valid parses, invalid / empty → None.
        cfg.delete_words.fallback_combo = Some("Ctrl+Backspace".to_string());
        assert!(cfg.delete_words.fallback_combo().is_some());
        cfg.delete_words.fallback_combo = Some("Ctrl+Space".to_string());
        assert!(cfg.delete_words.fallback_combo().is_none());
        cfg.delete_words.fallback_combo = Some("  ".to_string());
        assert!(cfg.delete_words.fallback_combo().is_none());
    }

    #[test]
    fn parse_plan_schema() {
        let raw = r#"{
            "trigger": {
                "mode": "doubletap",
                "doubleTapKey": "RControl",
                "combo": "Ctrl+Alt+Space",
                "holdKey": "RControl"
            },
            "maxRecordSec": 120,
            "language": "auto",
            "injection": "type",
            "micDevice": "default",
            "autostart": false
        }"#;
        let cfg: Config = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.trigger.mode, TriggerMode::Doubletap);
        assert_eq!(cfg.trigger.double_tap_key, "RControl");
        assert_eq!(cfg.max_record_sec, 120);
        assert_eq!(cfg.language, Language::Auto);
    }

    #[test]
    fn validate_clamps_max_record() {
        let mut cfg = Config::default();
        cfg.max_record_sec = 5;
        cfg.validate();
        assert_eq!(cfg.max_record_sec, 10);
        cfg.max_record_sec = 1000;
        cfg.validate();
        assert_eq!(cfg.max_record_sec, 600);
    }

    #[test]
    fn parse_combo_basic() {
        let c = parse_combo("Ctrl+Alt+Space").unwrap();
        assert!(c.ctrl && c.alt && !c.shift && !c.meta);
        let c = parse_combo("Cmd+Shift+P").unwrap();
        assert!(c.meta && c.shift && !c.ctrl && !c.alt);
        let c = parse_combo("ctrl+shift+f5").unwrap();
        assert!(c.ctrl && c.shift);
    }

    #[test]
    fn parse_combo_bad() {
        assert!(parse_combo("").is_none());
        assert!(parse_combo("Ctrl++").is_none());
        assert!(parse_combo("Ctrl+Space+Enter").is_none());
        assert!(parse_combo("Ctrl+Bogus").is_none());
    }

    #[test]
    fn validate_rules() {
        assert!(validate_combo("Space").is_err()); // no modifier
        assert!(validate_combo("Ctrl+Alt+Space").is_ok());
        #[cfg(target_os = "windows")]
        assert!(validate_combo("Alt+Space").is_err());
        #[cfg(target_os = "macos")]
        {
            assert!(validate_combo("Cmd+Space").is_err());
            assert!(validate_combo("Cmd+Shift+Space").is_err());
        }
    }

    #[test]
    fn key_names_resolve() {
        assert!(key_name_to_code("RControl").is_some());
        #[cfg(target_os = "macos")]
        assert!(key_name_to_code("RCommand").is_some());
        assert!(key_name_to_code("bogus").is_none());
        assert!(key_name_to_code("Space").is_some());
        // Ordinary (non-modifier) hold keys: Backslash is kVK_ANSI_Backslash.
        #[cfg(target_os = "macos")]
        assert_eq!(key_name_to_code("Backslash"), Some(keys::BACKSLASH));
        #[cfg(target_os = "macos")]
        assert_eq!(keys::BACKSLASH, 0x2A);
    }

    #[test]
    fn listen_trigger_spec_key_and_combo() {
        let mut cfg = Config::default();
        assert!(cfg.listen_trigger_spec().unwrap().is_none());
        cfg.wake_word.listen_trigger = Some("F9".to_string());
        assert!(matches!(
            cfg.listen_trigger_spec().unwrap(),
            Some(TriggerSpec::KeyPress { .. })
        ));
        cfg.wake_word.listen_trigger = Some("Ctrl+Alt+L".to_string());
        assert!(matches!(
            cfg.listen_trigger_spec().unwrap(),
            Some(TriggerSpec::Combo(_))
        ));
        cfg.wake_word.listen_trigger = Some("Bogus".to_string());
        assert!(cfg.listen_trigger_spec().is_err());
        // A bare key (even Space) is a valid single-press binding.
        cfg.wake_word.listen_trigger = Some("Space".to_string());
        assert!(matches!(
            cfg.listen_trigger_spec().unwrap(),
            Some(TriggerSpec::KeyPress { .. })
        ));
        // A malformed combination is rejected.
        cfg.wake_word.listen_trigger = Some("Ctrl++".to_string());
        assert!(cfg.listen_trigger_spec().is_err());
    }

    #[test]
    fn trigger_spec_default() {
        let cfg = Config::default();
        let spec = cfg.trigger_spec().unwrap();
        #[cfg(not(target_os = "macos"))]
        {
            match spec {
                TriggerSpec::DoubleTap(dt) => assert!(dt.keycode != 0),
                _ => panic!("expected doubletap"),
            }
        }
        // macOS default is Hold (RCommand): a double-tap would hit
        // system Dictation.
        #[cfg(target_os = "macos")]
        {
            match spec {
                TriggerSpec::Hold { keycode } => assert_eq!(keycode, keys::RIGHT_COMMAND),
                _ => panic!("expected hold on macOS"),
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn doubletap_on_dictation_keys_rejected() {
        // Fn/Globe, either Command, either Control — macOS Dictation presets.
        for key in ["Fn", "RCommand", "RControl"] {
            let mut cfg = Config::default();
            cfg.trigger.mode = TriggerMode::Doubletap;
            cfg.trigger.double_tap_key = key.to_string();
            assert!(cfg.trigger_spec().is_err(), "{key} must be rejected");
        }
        // Shift / Option double-tap are not Dictation presets.
        let mut cfg = Config::default();
        cfg.trigger.mode = TriggerMode::Doubletap;
        cfg.trigger.double_tap_key = "RShift".to_string();
        assert!(cfg.trigger_spec().is_ok());
        // Hold on the same keys is fine (Dictation needs a double press).
        let mut cfg = Config::default();
        cfg.trigger.mode = TriggerMode::Hold;
        cfg.trigger.hold_key = "Fn".to_string();
        assert!(cfg.trigger_spec().is_ok());
    }
}
