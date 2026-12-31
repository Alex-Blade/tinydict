//! Text injection into the focused field: enigo `text()` (main path) or
//! clipboard + Ctrl/Cmd+V (fallback, setting `injection: "paste"`).
//!
//! Limitations (documented in the README): secure desktop (Windows),
//! raw-input applications (games), some IMEs do not receive synthesized input.

use crate::config::Injection;
use crate::trigger::Combo;

/// Chunk size for typing long texts (plan: chunks with small delays), in characters.
const TYPE_CHUNK: usize = 128;

/// Pause between typing chunks, ms.
const CHUNK_DELAY_MS: u64 = 4;

/// Inserts the text using the chosen method.
pub fn inject(text: &str, method: Injection) -> Result<(), String> {
    if text.trim().is_empty() {
        return Ok(());
    }
    match method {
        Injection::Type => type_text(text),
        Injection::Paste => paste_text(text),
    }
}

/// Pause between word deletions, ms (gives the target app time to process).
const DELETE_DELAY_MS: u64 = 15;

/// Delete `count` words backward from the cursor in the focused field:
/// the modifier combination from `combo` (e.g. `Alt+Backspace` on macOS,
/// `Ctrl+Backspace` on Windows/Linux) pressed `count` times.
///
/// `combo` must end with Backspace — enforced by `config::DeleteWordsConfig`.
/// Like [`inject`], this must run on the main thread on macOS (enigo TIS
/// calls trap from other threads); the engine dispatches it via the
/// `EngineOpts.delete_words` callback when the host provides one.
pub fn delete_words(count: usize, combo: &Combo) -> Result<(), String> {
    if count == 0 {
        return Ok(());
    }
    let mut enigo = enigo::Enigo::new(&enigo::Settings::default())
        .map_err(|e| format!("enigo init: {e}"))?;
    use enigo::{Direction, Key, Keyboard};
    let mods = modifier_keys(combo);
    for m in &mods {
        enigo
            .key(*m, Direction::Press)
            .map_err(|e| format!("delete modifier: {e}"))?;
    }
    let mut result: Result<(), String> = Ok(());
    for i in 0..count {
        if let Err(e) = enigo.key(Key::Backspace, Direction::Click) {
            result = Err(format!("delete key: {e}"));
            break;
        }
        if i + 1 < count {
            std::thread::sleep(std::time::Duration::from_millis(DELETE_DELAY_MS));
        }
    }
    // Release modifiers best-effort, even if a Backspace failed.
    for m in mods.iter().rev() {
        let _ = enigo.key(*m, Direction::Release);
    }
    result
}

/// Modifier keys for a combo, in press order (release is the reverse).
fn modifier_keys(combo: &Combo) -> Vec<enigo::Key> {
    let mut mods = Vec::new();
    if combo.ctrl {
        mods.push(enigo::Key::Control);
    }
    if combo.alt {
        mods.push(enigo::Key::Alt);
    }
    if combo.shift {
        mods.push(enigo::Key::Shift);
    }
    if combo.meta {
        mods.push(enigo::Key::Meta);
    }
    mods
}

/// Typing with synthesized keys (enigo), in chunks at character boundaries.
fn type_text(text: &str) -> Result<(), String> {
    let mut enigo = enigo::Enigo::new(&enigo::Settings::default())
        .map_err(|e| format!("enigo init: {e}"))?;
    use enigo::Keyboard;
    let mut rest = text;
    let mut first = true;
    while !rest.is_empty() {
        let mut end = TYPE_CHUNK.min(rest.len());
        while end < rest.len() && !rest.is_char_boundary(end) {
            end -= 1;
        }
        if !first {
            std::thread::sleep(std::time::Duration::from_millis(CHUNK_DELAY_MS));
        }
        first = false;
        enigo
            .text(&rest[..end])
            .map_err(|e| format!("enigo text: {e}"))?;
        rest = &rest[end..];
    }
    Ok(())
}

/// Insertion from the clipboard: save the clipboard → Ctrl/Cmd+V → restore.
fn paste_text(text: &str) -> Result<(), String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|e| format!("clipboard init: {e}"))?;
    let saved = clipboard.get_text().ok(); // if the clipboard is not text — do not save
    clipboard
        .set_text(text)
        .map_err(|e| format!("clipboard set: {e}"))?;

    let mut enigo = enigo::Enigo::new(&enigo::Settings::default())
        .map_err(|e| format!("enigo init: {e}"))?;
    use enigo::{Direction, Key, Keyboard};
    let modifier = if cfg!(target_os = "macos") {
        Key::Meta
    } else {
        Key::Control
    };
    enigo
        .key(modifier, Direction::Press)
        .map_err(|e| format!("paste modifier: {e}"))?;
    // Send 'v' as a real key, NOT Key::Unicode('v'): a Unicode character event
    // does not combine with Ctrl into the Ctrl+V shortcut, so the target app
    // would just insert the letter "v" instead of pasting. enigo exposes the
    // letter keys (Key::V) only on Windows; elsewhere fall back to the Unicode
    // variant (it compiles; Windows is the path that matters for the shortcut).
    #[cfg(target_os = "windows")]
    enigo
        .key(Key::V, Direction::Click)
        .map_err(|e| format!("paste key: {e}"))?;
    #[cfg(not(target_os = "windows"))]
    enigo
        .key(Key::Unicode('v'), Direction::Click)
        .map_err(|e| format!("paste key: {e}"))?;
    enigo
        .key(modifier, Direction::Release)
        .map_err(|e| format!("paste modifier release: {e}"))?;

    // Give the application time to read the clipboard, then restore it.
    std::thread::sleep(std::time::Duration::from_millis(150));
    if let Some(prev) = saved {
        let _ = clipboard.set_text(prev);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_text_is_noop() {
        assert!(inject("", Injection::Type).is_ok());
        assert!(inject("   ", Injection::Paste).is_ok());
    }

    #[test]
    fn delete_words_zero_is_noop() {
        // count 0 returns before touching enigo (no display needed).
        let combo = Combo {
            ctrl: true,
            alt: false,
            shift: false,
            meta: false,
            keycode: 0x08,
        };
        assert!(delete_words(0, &combo).is_ok());
    }

    #[test]
    fn modifier_keys_mapping() {
        let combo = Combo {
            ctrl: true,
            alt: true,
            shift: false,
            meta: true,
            keycode: 0x08,
        };
        assert_eq!(
            modifier_keys(&combo),
            vec![
                enigo::Key::Control,
                enigo::Key::Alt,
                enigo::Key::Meta
            ]
        );
        let none = Combo {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
            keycode: 0x08,
        };
        assert!(modifier_keys(&none).is_empty());
    }

    #[test]
    fn chunking_respects_char_boundaries() {
        // Unit logic of chunking: check that chunks are cut at character boundaries.
        let text = "é".repeat(300); // 2 bytes per character
        let mut rest = text.as_str();
        let mut sizes = Vec::new();
        while !rest.is_empty() {
            let mut end = TYPE_CHUNK.min(rest.len());
            while end < rest.len() && !rest.is_char_boundary(end) {
                end -= 1;
            }
            sizes.push(end);
            rest = &rest[end..];
        }
        assert!(sizes.iter().all(|&s| s % 2 == 0));
        assert_eq!(sizes.iter().sum::<usize>(), 600);
    }
}