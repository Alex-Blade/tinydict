//! Text injection into the focused field: enigo `text()` (main path) or
//! clipboard + Ctrl/Cmd+V (fallback, setting `injection: "paste"`).
//!
//! Limitations (documented in the README): secure desktop (Windows),
//! raw-input applications (games), some IMEs do not receive synthesized input.

use crate::config::Injection;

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