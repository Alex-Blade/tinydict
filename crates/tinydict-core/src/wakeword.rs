//! Wake-word ("activation word") mode: continuous listening for a configured
//! phrase, plus optional stop-by-voice during recording.
//!
//! Pipeline: microphone → resample to 16 kHz → tinyasr streaming [`Session`]
//! (Silero VAD inside) → committed words → [`WakeMatcher`] → engine events.
//!
//! Matching is two-layer:
//! 1. **text** — normalized words (lowercase, no diacritics/punctuation) with
//!    a one-character edit-distance tolerance;
//! 2. **phonetic** (optional, espeak-ng) — words of both the configured phrase
//!    and the transcript are converted to IPA and compared, so the same word
//!    matches across scripts and languages ("дикт" ↔ "dict").
//!
//! The listener holds its own microphone stream while active; the stop monitor
//! runs during recording off a tap of the recording stream (no second capture).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};

use crate::asr::AsrEngine;
use crate::audio::{self, ChunkBuf};
use crate::resample::StreamResampler;

// ---------------------------------------------------------------------------
// Text normalization
// ---------------------------------------------------------------------------

/// Lowercase, fold common diacritics, drop everything non-alphabetic.
pub fn normalize_word(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for ch in word.chars() {
        let folded = fold_char(ch);
        if folded.is_alphabetic() {
            out.extend(folded.to_lowercase());
        }
    }
    out
}

/// A phrase → normalized words (empty words dropped).
pub fn normalize_phrase(phrase: &str) -> Vec<String> {
    phrase
        .split_whitespace()
        .map(normalize_word)
        .filter(|w| !w.is_empty())
        .collect()
}

/// Strip a trailing `phrase` from recognised text.
///
/// When a recording is ended by the stop word, that word lands at the very end
/// of the transcript. Removing it (case/punctuation-insensitive, aligned to word
/// boundaries via [`normalize_word`]) keeps the stop command out of the injected
/// text. Returns `text` unchanged when it does not end with `phrase`, or when the
/// phrase is empty. Only one trailing occurrence is removed.
pub fn strip_trailing_phrase(text: &str, phrase: &str) -> String {
    let phrase_words = normalize_phrase(phrase);
    if phrase_words.is_empty() {
        return text.to_string();
    }
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let n = phrase_words.len();
    if tokens.len() < n {
        return text.to_string();
    }
    let tail: Vec<String> = tokens[tokens.len() - n..]
        .iter()
        .map(|t| normalize_word(t))
        .collect();
    if tail == phrase_words {
        tokens[..tokens.len() - n].join(" ").trim().to_string()
    } else {
        text.to_string()
    }
}

/// Map a character to its base letter (common Latin diacritics); unknown
/// characters pass through unchanged.
fn fold_char(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' => 'a',
        'b' => 'b',
        'ç' | 'ć' => 'c',
        'd' | 'ď' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' => 'e',
        'g' | 'ĝ' => 'g',
        'h' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ī' => 'i',
        'j' => 'j',
        'k' | 'ķ' => 'k',
        'l' | 'ļ' | 'ł' => 'l',
        'ñ' | 'ń' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' => 'o',
        'p' => 'p',
        'r' | 'ŕ' => 'r',
        'ś' | 'š' => 's',
        'ù' | 'ú' | 'û' | 'ü' | 'ū' => 'u',
        'w' => 'w',
        'y' | 'ý' | 'ÿ' => 'y',
        'z' | 'ź' | 'ž' => 'z',
        other => other,
    }
}

/// Levenshtein distance over Unicode chars.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Words considered "the same": equal, or within one edit for words of
/// reasonable length (ASR slips like "дикт"/"диктв", "dict"/"dikt" match;
/// note: one edit also bridges genuinely different words — "dict"/"dick" —
/// an accepted trade-off for voice triggering; pick distinctive phrases).
fn words_close_text(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let min_len = a.chars().count().min(b.chars().count());
    min_len >= 3 && edit_distance(a, b) <= 1
}

/// IPA strings considered "the same": edit distance within a relative
/// tolerance. Cross-language cognates differ by a phoneme or two even after
/// normalization ("dict" → dɪkt vs "дикт" → dʲikt: insert ʲ + ɪ→i = 2 edits),
/// so the tolerance grows with word length: 1 + max_len/4.
fn words_close_phon(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let max_len = a.chars().count().max(b.chars().count());
    let tol = 1 + max_len / 4;
    edit_distance(a, b) <= tol
}

/// Normalize an espeak-ng IPA string: drop language-switch markers
/// ("(en)"), stress/length marks and combining diacritics; keep letters.
pub fn normalize_ipa(ipa: &str) -> String {
    let mut out = String::with_capacity(ipa.len());
    let mut in_marker = false;
    for ch in ipa.chars() {
        match ch {
            '(' => in_marker = true,
            ')' => in_marker = false,
            _ if in_marker => {}
            // Stress, length, tone, boundary marks.
            'ˈ' | 'ˌ' | 'ː' | '.' | '\'' | '_' | '|' | '‿' | ' ' | '\t' => {}
            c if c.is_alphabetic() => out.extend(c.to_lowercase()),
            _ => {} // combining marks and other modifiers
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Phonetics (espeak-ng)
// ---------------------------------------------------------------------------

/// espeak-ng backend: word → normalized IPA. Engines are created lazily, one
/// per voice (en/ru/uk); a missing data dir disables the phonetic layer.
pub struct Phonetics {
    data_dir: PathBuf,
    engines: HashMap<&'static str, espeak_ng::EspeakNg>,
    failed: bool,
}

impl Phonetics {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            engines: HashMap::new(),
            failed: false,
        }
    }

    /// Voice for a word by script: Ukrainian-specific letters → uk,
    /// other Cyrillic → ru, otherwise → en.
    fn voice_for(word: &str) -> &'static str {
        if word
            .chars()
            .any(|c| matches!(c, 'і' | 'І' | 'ї' | 'Ї' | 'є' | 'Є' | 'ґ' | 'Ґ'))
        {
            "uk"
        } else if word.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
            "ru"
        } else {
            "en"
        }
    }

    fn engine(&mut self, voice: &'static str) -> Option<&espeak_ng::EspeakNg> {
        if self.failed {
            return None;
        }
        if !self.engines.contains_key(voice) {
            match espeak_ng::EspeakNg::with_data_dir(voice, &self.data_dir) {
                Ok(e) => {
                    self.engines.insert(voice, e);
                }
                Err(e) => {
                    log::warn!("tinydict: espeak-ng voice {voice}: {e} (phonetic matching off)");
                    self.failed = true;
                    return None;
                }
            }
        }
        self.engines.get(voice)
    }

    /// Word → normalized IPA (None when the phonetic layer is unavailable).
    pub fn word_ipa(&mut self, word: &str) -> Option<String> {
        let voice = Self::voice_for(word);
        let engine = self.engine(voice)?;
        let ipa = engine.text_to_phonemes(word).ok()?;
        let norm = normalize_ipa(&ipa);
        if norm.is_empty() {
            None
        } else {
            Some(norm)
        }
    }
}

// ---------------------------------------------------------------------------
// Wake matcher
// ---------------------------------------------------------------------------

/// What a matcher looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    /// Activation phrase (while listening).
    Wake,
    /// Stop phrase (while recording).
    Stop,
}

/// Rolling-window phrase matcher over committed ASR words.
pub struct WakeMatcher {
    kind: MatchKind,
    words: Vec<String>,
    ipa: Vec<String>,
    phonetic: bool,
    phon: Phonetics,
    recent: VecDequeWord,
    cap: usize,
}

type VecDequeWord = std::collections::VecDeque<(String, String)>;

impl WakeMatcher {
    /// Builds a matcher for `phrase`. `stop_phrase` is not used here (the stop
    /// monitor builds its own matcher with [`MatchKind::Stop`]); kept in the
    /// signature for symmetry with the engine config.
    pub fn new(
        kind: MatchKind,
        phrase: &str,
        phonetic: bool,
        espeak_data_dir: &Path,
    ) -> Result<Self, String> {
        let words = normalize_phrase(phrase);
        if words.is_empty() {
            return Err(format!("wake phrase is empty: {phrase:?}"));
        }
        let mut phon = Phonetics::new(espeak_data_dir.to_path_buf());
        let ipa = if phonetic {
            words
                .iter()
                .map(|w| phon.word_ipa(w).unwrap_or_default())
                .collect()
        } else {
            Vec::new()
        };
        let cap = words.len() + 2;
        Ok(Self {
            kind,
            words,
            ipa,
            phonetic,
            phon,
            recent: VecDequeWord::new(),
            cap,
        })
    }

    /// Feed committed words; true when the phrase matched (window resets).
    /// The check runs after **every** word: a batch can contain several
    /// sentences, and the phrase may complete mid-batch.
    pub fn feed(&mut self, commit_words: &[tinyasr::Word]) -> bool {
        for w in commit_words {
            let norm = normalize_word(&w.text);
            if norm.is_empty() {
                continue;
            }
            let ipa = if self.phonetic {
                self.phon.word_ipa(&norm).unwrap_or_default()
            } else {
                String::new()
            };
            self.recent.push_back((norm, ipa));
            if self.recent.len() > self.cap {
                self.recent.pop_front();
            }
            if self.check() {
                return true;
            }
        }
        false
    }

    /// Does the tail of the rolling window match the phrase?
    fn check(&self) -> bool {
        let n = self.words.len();
        if self.recent.len() < n {
            return false;
        }
        let window: Vec<&(String, String)> = self.recent.iter().rev().take(n).rev().collect();
        let mut text_all = true;
        let mut phon_all = true;
        for (i, (rw, ripa)) in window.iter().enumerate() {
            let pw = &self.words[i];
            if !words_close_text(rw, pw) {
                text_all = false;
            }
            if self.phonetic {
                let pipa = &self.ipa[i];
                if ripa.is_empty() || pipa.is_empty() || !words_close_phon(ripa, pipa) {
                    phon_all = false;
                }
            }
        }
        let hit = text_all || (self.phonetic && phon_all);
        if hit {
            // Cooldown: the phrase is consumed, the window starts over.
            // (feed() takes &mut self — clearing happens in the caller path
            // via `feed_checked`; here we only report.)
        }
        hit
    }

    /// Clear the rolling window (after a hit — cooldown).
    pub fn reset(&mut self) {
        self.recent.clear();
    }

    pub fn kind(&self) -> MatchKind {
        self.kind
    }
}

// ---------------------------------------------------------------------------
// tinyasr session options for live listeners
// ---------------------------------------------------------------------------

/// Recognition languages for a session listening for `phrase`, estimated
/// from the phrase's script:
///
/// - Latin only → `en`;
/// - Cyrillic only → `ru` + `uk` (script alone cannot tell them apart);
/// - mixed scripts / no letters → all model languages.
///
/// Fixing the language matters twice over: a single short utterance in a
/// multi-language session makes the end-of-turn/language head pick wrong
/// ("dict" heard as Russian, "stop" hallucinated in Ukrainian), and every
/// re-decode runs one full-context pass per allowed language.
/// The result is intersected with the model's actual languages.
pub fn estimate_langs(phrase: &str, all: &[String]) -> Vec<String> {
    let has = |pred: fn(char) -> bool| phrase.chars().any(|c| pred(c));
    let latin = has(|c| c.is_ascii_alphabetic());
    let cyrillic = has(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let wanted: &[&str] = match (latin, cyrillic) {
        (true, false) => &["en"],
        (false, true) => &["ru", "uk"],
        _ => &[], // all
    };
    let mut langs: Vec<String> = if wanted.is_empty() {
        all.to_vec()
    } else {
        wanted
            .iter()
            .filter(|w| all.iter().any(|a| a == **w))
            .map(|s| s.to_string())
            .collect()
    };
    if langs.is_empty() {
        langs = all.to_vec(); // model has none of the wanted languages — fall back
    }
    langs
}

fn listener_options(langs: &[String]) -> tinyasr::Options {
    let start = Instant::now();
    let mut opt = tinyasr::Options::default();
    opt.start_lang = langs.first().cloned().unwrap_or_default();
    opt.beam = 1; // greedy: the listener does not need beam search
    opt.low_cpu = true; // save CPU in live sessions
    opt.clock = Some(Box::new(move || start.elapsed().as_secs_f64()));
    opt
}

fn make_session<'a>(
    asr: &'a AsrEngine,
    langs: &[String],
) -> Option<tinyasr::Session<'a>> {
    let lang_refs: Vec<&str> = langs.iter().map(String::as_str).collect();
    if lang_refs.is_empty() {
        return None;
    }
    Some(tinyasr::Session::new(
        asr.models(),
        &lang_refs,
        listener_options(langs),
    ))
}

// ---------------------------------------------------------------------------
// Listener (wake word while idle)
// ---------------------------------------------------------------------------

/// Events the listener sends to the engine.
#[derive(Debug)]
pub enum ListenerEvent {
    /// The wake phrase was recognized.
    Wake,
    /// Fatal listener error (the listener stopped itself).
    Failed(String),
}

/// Parameters for [`spawn_listener`].
pub struct ListenerOpts {
    /// "default"/None → default device; otherwise an exact name.
    pub device: Option<String>,
    /// tinyasr language codes for the session.
    pub langs: Vec<String>,
    /// Activation phrase (any script; matched textually + phonetically).
    pub phrase: String,
    /// Phonetic (espeak-ng) matching layer.
    pub phonetic: bool,
    /// Unpacked espeak-ng data directory.
    pub espeak_data_dir: PathBuf,
}

/// Handle to a running listener: [`Listener::stop`] waits for the thread.
pub struct Listener {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Listener {
    /// Spawns the listener thread. `on_event` is called on wake/fatal error
    /// (from the listener thread; must not block).
    pub fn spawn<F>(asr: Arc<AsrEngine>, opts: ListenerOpts, on_event: F) -> Self
    where
        F: Fn(ListenerEvent) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("tinydict-listener".into())
            .spawn(move || {
                match run_listener(asr, opts, stop2, &on_event) {
                    Ok(()) => log::info!("tinydict: listener stopped"),
                    Err(e) => {
                        log::error!("tinydict: listener: {e}");
                        on_event(ListenerEvent::Failed(e));
                    }
                }
            })
            .expect("spawn listener thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// Stops the listener and waits for the thread (fast: ≤ one poll cycle).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_listener<F>(
    asr: Arc<AsrEngine>,
    opts: ListenerOpts,
    stop: Arc<AtomicBool>,
    on_event: &F,
) -> Result<(), String>
where
    F: Fn(ListenerEvent),
{
    let (device, native_rate, channels, format) = audio::choose_input(opts.device.as_deref())?;
    log::info!(
        "tinydict: listener: mic {} Hz, {channels} ch, phrase {:?}",
        native_rate,
        opts.phrase
    );

    let mut matcher = WakeMatcher::new(
        MatchKind::Wake,
        &opts.phrase,
        opts.phonetic,
        &opts.espeak_data_dir,
    )?;
    let mut session = match make_session(asr.as_ref(), &opts.langs) {
        Some(s) => s,
        None => return Err("no languages for the listener session".into()),
    };
    let mut resampler = StreamResampler::new(native_rate);

    // Audio callback → shared buffer (the audio thread never blocks).
    let buf = ChunkBuf::new(256);
    let cb_stop = Arc::clone(&stop);
    let cb_buf = Arc::clone(&buf);
    let data_cb = move |data: &cpal::Data, _: &cpal::InputCallbackInfo| {
        if cb_stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(mono) = audio::convert_to_mono_f32(data, channels) else {
            return;
        };
        cb_buf.push(native_rate, mono);
    };
    let err_stop = Arc::clone(&stop);
    let err_cb = move |e: cpal::Error| {
        if matches!(e.kind(), cpal::ErrorKind::Xrun) {
            return; // glitch, cpal keeps delivering
        }
        log::warn!("tinydict: listener stream error: {e}");
        err_stop.store(true, Ordering::Relaxed);
    };

    let stream_config = cpal::StreamConfig {
        channels,
        sample_rate: native_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = device
        .build_input_stream_raw(
            stream_config,
            format,
            data_cb,
            err_cb,
            Some(Duration::from_secs(5)),
        )
        .map_err(|e| format!("listener stream build: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("listener stream play: {e}"))?;

    let target_raw = (native_rate as usize / 4).max(1600); // ~250 ms batches
    let mut raw_acc: Vec<f32> = Vec::with_capacity(target_raw * 2);

    while !stop.load(Ordering::Relaxed) {
        let chunks = buf.drain();
        if chunks.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        for c in chunks {
            raw_acc.extend_from_slice(&c.samples);
        }
        if raw_acc.len() >= target_raw {
            let out = resampler.push(&raw_acc);
            raw_acc.clear();
            if match_commit(&mut session, &mut matcher, &out) {
                log::info!("tinydict: wake phrase matched");
                matcher.reset();
                on_event(ListenerEvent::Wake);
                return Ok(()); // engine will stop the listener
            }
        }
    }
    drop(stream);
    Ok(())
}

/// Feed resampled audio to the session; true when a committed phrase matched.
fn match_commit(
    session: &mut tinyasr::Session<'_>,
    matcher: &mut WakeMatcher,
    audio: &[f32],
) -> bool {
    for ev in session.push(audio) {
        if let tinyasr::Event::Commit(words) = ev {
            if matcher.feed(&words) {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Stop monitor (stop-by-voice during recording)
// ---------------------------------------------------------------------------

/// Handle to a running stop monitor.
pub struct StopMonitor {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StopMonitor {
    /// Spawns the monitor: consumes recording tap chunks (from `buf`, filled
    /// by the recording callback), watches for the stop phrase, and sets
    /// `record_stop` when it matches.
    pub fn spawn(
        asr: Arc<AsrEngine>,
        phrase: String,
        phonetic: bool,
        espeak_data_dir: PathBuf,
        langs: Vec<String>,
        buf: Arc<ChunkBuf>,
        record_stop: Arc<AtomicBool>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("tinydict-stopmon".into())
            .spawn(move || {
                match run_stop_monitor(
                    asr,
                    phrase,
                    phonetic,
                    espeak_data_dir,
                    langs,
                    buf,
                    stop2,
                    record_stop,
                ) {
                    Ok(()) => log::info!("tinydict: stop monitor stopped"),
                    Err(e) => log::error!("tinydict: stop monitor: {e}"),
                }
            })
            .expect("spawn stop monitor thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// Stops the monitor and waits for the thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for StopMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_stop_monitor(
    asr: Arc<AsrEngine>,
    phrase: String,
    phonetic: bool,
    espeak_data_dir: PathBuf,
    langs: Vec<String>,
    buf: Arc<ChunkBuf>,
    stop: Arc<AtomicBool>,
    record_stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut matcher = WakeMatcher::new(MatchKind::Stop, &phrase, phonetic, &espeak_data_dir)?;
    let mut session: Option<tinyasr::Session<'_>> = None;
    let mut resampler: Option<StreamResampler> = None;
    let mut raw_acc: Vec<f32> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        let chunks = buf.drain();
        if chunks.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        for c in chunks {
            let rate = c.rate;
            if resampler.is_none() {
                resampler = Some(StreamResampler::new(rate));
                session = make_session(asr.as_ref(), &langs);
                if session.is_none() {
                    return Err("no languages for the stop monitor session".into());
                }
            }
            raw_acc.extend_from_slice(&c.samples);
            let target = (rate as usize / 4).max(1600); // ~250 ms batches
            if raw_acc.len() >= target {
                let rs = resampler.as_mut().unwrap();
                let sess = session.as_mut().unwrap();
                let out = rs.push(&raw_acc);
                raw_acc.clear();
                if match_commit(sess, &mut matcher, &out) {
                    log::info!("tinydict: stop phrase matched — stopping recording");
                    record_stop.store(true, Ordering::Relaxed);
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_folds_diacritics_and_punct() {
        assert_eq!(normalize_word("Dict!"), "dict");
        assert_eq!(normalize_word("дикт."), "дикт");
        assert_eq!(normalize_word("Déjà"), "deja");
        assert_eq!(normalize_word("123"), "");
        assert_eq!(normalize_phrase("  Hey,  DICT!  "), vec!["hey".to_string(), "dict".to_string()]);
    }

    #[test]
    fn strip_trailing_stop_word() {
        // single word, with trailing punctuation
        assert_eq!(strip_trailing_phrase("привет мир стоп.", "стоп"), "привет мир");
        // case-insensitive
        assert_eq!(strip_trailing_phrase("Hello STOP", "stop"), "Hello");
        // multi-word phrase
        assert_eq!(strip_trailing_phrase("some text до свидания", "до свидания"), "some text");
        // not at the end → unchanged
        assert_eq!(strip_trailing_phrase("стоп привет", "стоп"), "стоп привет");
        // no match → unchanged
        assert_eq!(strip_trailing_phrase("привет мир", "стоп"), "привет мир");
        // only the stop word → empty (nothing to inject)
        assert_eq!(strip_trailing_phrase("стоп", "стоп"), "");
        // empty phrase → unchanged
        assert_eq!(strip_trailing_phrase("привет стоп", ""), "привет стоп");
    }

    #[test]
    fn edit_distance_basics() {
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("abc", "abd"), 1);
        assert_eq!(edit_distance("", "ab"), 2);
        assert_eq!(edit_distance("дикт", "диктв"), 1);
    }

    #[test]
    fn words_close_rules() {
        assert!(words_close_text("dict", "dict"));
        assert!(words_close_text("дикт", "диктв")); // 1 edit, len ≥ 3
        // Short words need an exact match ("dict" vs "dik" — 1 edit but len < 3 min).
        assert!(!words_close_text("dict", "dik"));
    }

    #[test]
    fn normalize_ipa_strips_marks_and_lang_markers() {
        assert_eq!(normalize_ipa("(en)hˈeɪ dʲˈikt"), "heɪdʲikt");
        assert_eq!(normalize_ipa("dˈɪkt"), "dɪkt");
    }

    #[test]
    fn phon_cross_language_close() {
        // "dict" (en, dɪkt) vs "дикт" (ru, dʲikt): insert ʲ + ɪ→i = 2 edits.
        assert!(words_close_phon("dɪkt", "dʲikt"));
        assert!(words_close_phon("dikt", "dʲikt"));
        assert!(!words_close_phon("dikt", "kəmpjuːtə"));
    }

    fn word(t: &str) -> tinyasr::Word {
        tinyasr::Word {
            text: t.to_string(),
            start: 0.0,
            end: 0.1,
            join: false,
        }
    }

    #[test]
    fn matcher_text_window() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // Partial phrase — no hit.
        assert!(!m.feed(&[word("hey")]));
        // Full phrase — hit.
        assert!(m.feed(&[word("dict")]));
        m.reset();
        // One-edit slip still matches.
        assert!(!m.feed(&[word("hey")]));
        assert!(m.feed(&[word("dikt")])); // "dikt" vs "dict": 1 edit
        m.reset();
        // Unrelated words — no hit.
        assert!(!m.feed(&[word("hello")]));
        assert!(!m.feed(&[word("world")]));
    }

    #[test]
    fn matcher_window_spans_commits() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // Words arrive in separate commits — the rolling window must span them.
        assert!(!m.feed(&[word("hey")]));
        assert!(m.feed(&[word("dict")]));
    }

    #[test]
    fn matcher_hits_mid_batch() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "big dict", false, &dir).unwrap();
        // The phrase completes mid-batch (more words follow in the same
        // commit) — the check must run per word, not per batch.
        assert!(m.feed(&[
            word("Hey"),
            word("big"),
            word("dict"),
            word("Vict.")
        ]));
    }

    #[test]
    fn matcher_extra_words_do_not_block() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // Noise before the phrase — the window takes the tail.
        assert!(!m.feed(&[word("blah")]));
        assert!(!m.feed(&[word("hey")]));
        assert!(m.feed(&[word("dict")]));
    }

    #[test]
    fn matcher_empty_phrase_rejected() {
        let dir = std::env::temp_dir();
        assert!(WakeMatcher::new(MatchKind::Wake, "   ", false, &dir).is_err());
    }

    #[test]
    fn estimate_langs_by_script() {
        let all = vec!["en".to_string(), "ru".to_string(), "uk".to_string()];
        assert_eq!(estimate_langs("hey dict", &all), vec!["en"]);
        assert_eq!(estimate_langs("дикт", &all), vec!["ru", "uk"]);
        assert_eq!(estimate_langs("hey дикт", &all), all); // mixed → all
        assert_eq!(estimate_langs("123", &all), all); // no letters → all
        // Intersection with the model's languages.
        let en_ru = vec!["en".to_string(), "ru".to_string()];
        assert_eq!(estimate_langs("дикт", &en_ru), vec!["ru"]);
        // Model without any wanted language → fall back to all.
        let de = vec!["de".to_string()];
        assert_eq!(estimate_langs("hey dict", &de), de);
    }
}