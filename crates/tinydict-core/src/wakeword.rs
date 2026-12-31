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

use std::collections::{HashMap, VecDeque};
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

/// Strip a leading `phrase` from recognised text.
///
/// The wake listener hands its recent audio (a pre-roll) to the recording so the
/// words spoken right after the activation phrase are not lost while the capture
/// stream starts up. That pre-roll also contains the phrase itself, so the
/// transcript begins with it; this removes it — plus any stray tokens produced by
/// the silence before the phrase. The phrase is matched fuzzily (ASR slips) within
/// the first few tokens. Returns `text` unchanged when the phrase is not found
/// near the start, or when the phrase is empty.
pub fn strip_leading_phrase(text: &str, phrase: &str) -> String {
    let phrase_words = normalize_phrase(phrase);
    if phrase_words.is_empty() {
        return text.to_string();
    }
    let n = phrase_words.len();
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() < n {
        return text.to_string();
    }
    // The phrase sits at the start; allow a few stray tokens (silence
    // hallucinations) before it, but never search the whole text — a phrase
    // deeper in is content the speaker dictated, not the activation.
    let max_start = tokens.len().saturating_sub(n).min(3);
    for start in 0..=max_start {
        let mut all = true;
        for (i, tw) in tokens[start..start + n].iter().enumerate() {
            if !words_close_text(&normalize_word(tw), &phrase_words[i]) {
                all = false;
                break;
            }
        }
        if all {
            return tokens[start + n..].join(" ").trim().to_string();
        }
    }
    text.to_string()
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
    /// word → normalized IPA, memoized. Live `Partial` hypotheses re-synthesize
    /// the same words on every streaming pass, so caching keeps the listener
    /// thread cheap. An empty value means "synthesized to nothing" (cached too).
    cache: HashMap<String, String>,
    failed: bool,
}

impl Phonetics {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            engines: HashMap::new(),
            cache: HashMap::new(),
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
        if let Some(cached) = self.cache.get(word) {
            return if cached.is_empty() {
                None
            } else {
                Some(cached.clone())
            };
        }
        let voice = Self::voice_for(word);
        let engine = self.engine(voice)?;
        let ipa = engine.text_to_phonemes(word).ok()?;
        let norm = normalize_ipa(&ipa);
        self.cache.insert(word.to_string(), norm.clone());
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
        let window: Vec<(String, String)> = self.recent.iter().cloned().collect();
        self.tail_matches(&window)
    }

    /// Feed the live (not-yet-final) hypothesis from a `Partial` event; true
    /// when the phrase occurs in the current utterance.
    ///
    /// Unlike [`feed`], the hypothesis words are **not** persisted into the
    /// rolling window: a `Partial` is re-emitted on every streaming pass and
    /// refines itself, so each snapshot is checked on its own. The committed
    /// window is prepended so a phrase spanning a mid-utterance pause still
    /// matches. The phrase is looked for at **any** position (not just the
    /// tail): a streaming pass can deliver the phrase plus the words that
    /// follow it in one snapshot, and the phrase must still be caught. This is
    /// what makes wake/stop detection immediate (mid-utterance) instead of
    /// waiting for the end-of-turn pause a `Commit` requires.
    pub fn feed_hypothesis(&mut self, open: &[tinyasr::Word], tail: &[tinyasr::Word]) -> bool {
        let mut combined: Vec<(String, String)> = self.recent.iter().cloned().collect();
        for w in open.iter().chain(tail.iter()) {
            let norm = normalize_word(&w.text);
            if norm.is_empty() {
                continue;
            }
            let ipa = if self.phonetic {
                self.phon.word_ipa(&norm).unwrap_or_default()
            } else {
                String::new()
            };
            combined.push((norm, ipa));
        }
        self.matches_anywhere(&combined)
    }

    /// Does the tail of `window` (its last [`WakeMatcher::words`] entries) match
    /// the phrase?
    fn tail_matches(&self, window: &[(String, String)]) -> bool {
        let n = self.words.len();
        if window.len() < n {
            return false;
        }
        self.matches_at(window, window.len() - n)
    }

    /// Does the phrase occur as a consecutive run of [`WakeMatcher::words`]
    /// anywhere in `window`? Used for live hypotheses, where the phrase may be
    /// followed by words that arrived in the same streaming snapshot.
    fn matches_anywhere(&self, window: &[(String, String)]) -> bool {
        let n = self.words.len();
        if window.len() < n {
            return false;
        }
        (0..=window.len() - n).any(|start| self.matches_at(window, start))
    }

    /// Does the phrase match the `n` words of `window` starting at `start`?
    /// Text match or (when phonetic is on) phonetic match.
    fn matches_at(&self, window: &[(String, String)], start: usize) -> bool {
        let n = self.words.len();
        let mut text_all = true;
        let mut phon_all = true;
        for (i, (rw, ripa)) in window[start..start + n].iter().enumerate() {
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
        text_all || (self.phonetic && phon_all)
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
// Delete-words command matcher ("delete {n} words" template)
// ---------------------------------------------------------------------------

/// A parsed delete-words template: fixed prefix words, one `{n}` count slot,
/// fixed suffix words. All fixed words are stored normalized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteTemplate {
    pub prefix: Vec<String>,
    pub suffix: Vec<String>,
}

impl DeleteTemplate {
    /// Parse a template with exactly one `{n}` placeholder. The prefix must
    /// be non-empty (a bare count is not a command); the suffix may be empty.
    pub fn from_template(template: &str) -> Result<Self, String> {
        if template.matches("{n}").count() != 1 {
            return Err(format!(
                "delete-words template must contain exactly one {{n}} placeholder: {template:?}"
            ));
        }
        let (pre, suf) = template
            .split_once("{n}")
            .ok_or_else(|| format!("delete-words template is missing {{n}}: {template:?}"))?;
        let prefix = normalize_phrase(pre);
        if prefix.is_empty() {
            return Err(format!(
                "delete-words template needs words before {{n}}: {template:?}"
            ));
        }
        Ok(Self {
            prefix,
            suffix: normalize_phrase(suf),
        })
    }

    /// Total number of words in a matched utterance.
    pub fn total_words(&self) -> usize {
        self.prefix.len() + 1 + self.suffix.len()
    }
}

/// Number words 1..=20 in en/ru/uk (normalized forms; `п'ять` → `пять`).
/// The phonetic layer is deliberately not used for numbers: short words are
/// too easy to confuse, and a wrong count deletes the wrong amount.
fn number_word_value(normalized: &str) -> Option<usize> {
    const EN: [&str; 20] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
        "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen",
        "seventeen", "eighteen", "nineteen", "twenty",
    ];
    const RU: [&str; 20] = [
        "один", "два", "три", "четыре", "пять", "шесть", "семь", "восемь",
        "девять", "десять", "одиннадцать", "двенадцать", "тринадцать",
        "четырнадцать", "пятнадцать", "шестнадцать", "семнадцать",
        "восемнадцать", "девятнадцать", "двадцать",
    ];
    const UK: [&str; 20] = [
        "один", "два", "три", "чотири", "пять", "шість", "сім", "вісім",
        "девять", "десять", "одинадцять", "дванадцять", "тринадцять",
        "чотирнадцять", "п'ятнадцять", "шістнадцять", "сімнадцять",
        "вісімнадцять", "дев'ятнадцять", "двадцять",
    ];
    // UK entries above use the raw apostrophe forms for "п'ятнадцять" etc.;
    // normalize_word drops the apostrophe, so look those up in normalized form.
    if let Some(i) = EN.iter().position(|w| *w == normalized) {
        return Some(i + 1);
    }
    if let Some(i) = RU.iter().position(|w| *w == normalized) {
        return Some(i + 1);
    }
    for (i, w) in UK.iter().enumerate() {
        if normalize_word(w) == normalized {
            return Some(i + 1);
        }
    }
    None
}

/// Parse the count slot: raw digits first (`normalize_word` drops digits),
/// then a number word by its normalized form. `None` for anything else.
fn parse_number_token(raw: &str, normalized: &str) -> Option<usize> {
    let raw = raw.trim();
    if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
        return raw.parse::<usize>().ok().filter(|&n| n >= 1);
    }
    number_word_value(normalized)
}

fn is_digit_token(raw: &str) -> bool {
    !raw.trim().is_empty() && raw.trim().chars().all(|c| c.is_ascii_digit())
}

/// Does a token sequence (raw + normalized) match the template? Exact length,
/// fuzzy fixed words (one edit, like wake), exact count slot.
fn match_delete_sequence(
    tokens: &[(String, String)],
    template: &DeleteTemplate,
    max_words: usize,
) -> Option<usize> {
    if tokens.len() != template.total_words() {
        return None;
    }
    let p = template.prefix.len();
    for (i, pw) in template.prefix.iter().enumerate() {
        if !words_close_text(&tokens[i].1, pw) {
            return None;
        }
    }
    let n = parse_number_token(&tokens[p].0, &tokens[p].1)?;
    if n > max_words {
        return None;
    }
    for (j, sw) in template.suffix.iter().enumerate() {
        if !words_close_text(&tokens[p + 1 + j].1, sw) {
            return None;
        }
    }
    Some(n)
}

/// Whole-transcript check for the hotkey path: the transcript must be
/// exactly the command (no extra words) to trigger a deletion. Returns the
/// count, or `None` when it is not the command (or the template is invalid).
pub fn match_delete_transcript(text: &str, template: &str, max_words: usize) -> Option<usize> {
    let template = DeleteTemplate::from_template(template).ok()?;
    let tokens: Vec<(String, String)> = text
        .split_whitespace()
        .map(|tok| (tok.to_string(), normalize_word(tok)))
        // Drop punctuation-only tokens; keep digit tokens (their normalized
        // form is empty, but the raw form carries the count).
        .filter(|(raw, norm)| !norm.is_empty() || is_digit_token(raw))
        .collect();
    match_delete_sequence(&tokens, &template, max_words)
}

/// Rolling-window matcher for the Listening path. Unlike [`WakeMatcher`] it
/// only checks committed words: deletion is irreversible, so a live
/// `Partial` hypothesis must never fire it.
pub struct DeleteWordsMatcher {
    template: DeleteTemplate,
    max_words: usize,
    recent: VecDeque<(String, String)>,
    cap: usize,
}

impl DeleteWordsMatcher {
    pub fn new(template: &str, max_words: usize) -> Result<Self, String> {
        let template = DeleteTemplate::from_template(template)?;
        let cap = template.total_words() + 2;
        Ok(Self {
            template,
            max_words,
            recent: VecDeque::new(),
            cap,
        })
    }

    /// Feed committed words; `Some(n)` when the tail matches the template
    /// (window resets). The check runs after every word, mid-batch included.
    pub fn feed(&mut self, commit_words: &[tinyasr::Word]) -> Option<usize> {
        for w in commit_words {
            let norm = normalize_word(&w.text);
            if norm.is_empty() && !is_digit_token(&w.text) {
                continue;
            }
            self.recent.push_back((w.text.clone(), norm));
            if self.recent.len() > self.cap {
                self.recent.pop_front();
            }
            let window: Vec<(String, String)> = self.recent.iter().cloned().collect();
            if let Some(n) = match_delete_sequence(&window[window.len().saturating_sub(self.template.total_words())..], &self.template, self.max_words) {
                self.reset();
                return Some(n);
            }
        }
        None
    }

    pub fn reset(&mut self) {
        self.recent.clear();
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
    ///
    /// `preroll` is the listener's recent raw audio (at `rate`, mono): the words
    /// spoken right after the phrase, which the recording would otherwise miss
    /// while its capture stream starts up. The engine prepends it to the
    /// recording (and strips the phrase itself from the transcript).
    Wake { preroll: Vec<f32>, rate: u32 },
    /// Fatal listener error (the listener stopped itself).
    Failed(String),
    /// The delete-words command was recognized (committed words only).
    /// Unlike `Wake`, the listener keeps running after this event.
    DeleteWords { count: usize },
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
    /// Delete-words template (e.g. `"удали {n} слов"`); `None` → disabled.
    /// The matcher runs on committed words only and does not stop listening.
    pub delete_template: Option<String>,
    /// Upper bound for the delete-words count.
    pub delete_max_words: usize,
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
    // Delete-words matcher is optional: a bad template disables it (with a
    // warning) instead of killing the listener.
    let mut delete_matcher = match &opts.delete_template {
        Some(template) => match DeleteWordsMatcher::new(template, opts.delete_max_words) {
            Ok(m) => Some(m),
            Err(e) => {
                log::warn!("tinydict: delete-words disabled: {e}");
                None
            }
        },
        None => None,
    };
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
    // Rolling pre-roll: the last ~1.5 s of raw audio. Recognition lags the
    // microphone, so by the time the phrase is detected the speaker has often
    // already started the next words; handing this buffer to the recording keeps
    // them instead of letting the listener session swallow them.
    let max_preroll = ((native_rate as f32) * 1.5) as usize;
    let mut preroll: Vec<f32> = Vec::with_capacity(max_preroll + target_raw * 2);

    while !stop.load(Ordering::Relaxed) {
        let chunks = buf.drain();
        if chunks.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        for c in chunks {
            preroll.extend_from_slice(&c.samples);
            raw_acc.extend_from_slice(&c.samples);
        }
        if preroll.len() > max_preroll {
            let excess = preroll.len() - max_preroll;
            preroll.drain(..excess);
        }
        if raw_acc.len() >= target_raw {
            let out = resampler.push(&raw_acc);
            raw_acc.clear();
            if let Some(hit) = match_listener(&mut session, &mut matcher, &mut delete_matcher, &out) {
                if let ListenerHit::Delete(count) = hit {
                    log::info!("tinydict: delete-words command matched (n={count})");
                    matcher.reset();
                    if let Some(dm) = &mut delete_matcher {
                        dm.reset();
                    }
                    // Drop the command audio so it does not leak into the
                    // next recording's pre-roll; keep listening.
                    preroll.clear();
                    on_event(ListenerEvent::DeleteWords { count });
                    continue;
                }
                log::info!("tinydict: wake phrase matched");
                matcher.reset();
                // Recognition took some ms; the audio callback kept filling the
                // buffer meanwhile. Drain those last chunks into the pre-roll so
                // it really ends at the detection moment, not before it.
                for c in buf.drain() {
                    preroll.extend_from_slice(&c.samples);
                }
                if preroll.len() > max_preroll {
                    let excess = preroll.len() - max_preroll;
                    preroll.drain(..excess);
                }
                on_event(ListenerEvent::Wake {
                    preroll,
                    rate: native_rate,
                });
                return Ok(()); // engine will stop the listener
            }
        }
    }
    drop(stream);
    Ok(())
}

/// What the listener matched in a batch of audio.
enum ListenerHit {
    /// Wake phrase (Commit or Partial) — start recording.
    Wake,
    /// Delete-words command (Commit only) — delete, keep listening.
    Delete(usize),
}

/// Feed resampled audio to the listener session; the first hit wins.
/// Delete is checked before wake on `Commit` (a delete command must not
/// start a recording), and delete never fires on a `Partial` hypothesis.
fn match_listener(
    session: &mut tinyasr::Session<'_>,
    matcher: &mut WakeMatcher,
    delete_matcher: &mut Option<DeleteWordsMatcher>,
    audio: &[f32],
) -> Option<ListenerHit> {
    for ev in session.push(audio) {
        match ev {
            tinyasr::Event::Commit(words) => {
                if let Some(dm) = delete_matcher.as_mut() {
                    if let Some(n) = dm.feed(&words) {
                        return Some(ListenerHit::Delete(n));
                    }
                }
                if matcher.feed(&words) {
                    return Some(ListenerHit::Wake);
                }
            }
            tinyasr::Event::Partial { open, tail } => {
                if matcher.feed_hypothesis(&open, &tail) {
                    return Some(ListenerHit::Wake);
                }
            }
            _ => {}
        }
    }
    None
}

/// Feed resampled audio to the session; true when the phrase matched.
///
/// Matches on both `Commit` (final words, emitted at the end-of-turn pause) and
/// `Partial` (the live streaming hypothesis). Matching `Partial` too is what
/// makes detection immediate: the phrase is recognised as soon as it is heard,
/// without waiting for the speaker to pause — otherwise the user has to stop
/// talking before recording starts, and anything spoken right after the wake
/// word is swallowed by the listener session.
fn match_commit(
    session: &mut tinyasr::Session<'_>,
    matcher: &mut WakeMatcher,
    audio: &[f32],
) -> bool {
    for ev in session.push(audio) {
        match ev {
            tinyasr::Event::Commit(words) => {
                if matcher.feed(&words) {
                    return true;
                }
            }
            tinyasr::Event::Partial { open, tail } => {
                if matcher.feed_hypothesis(&open, &tail) {
                    return true;
                }
            }
            _ => {}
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
    fn strip_leading_wake_phrase() {
        // phrase at the very start
        assert_eq!(strip_leading_phrase("газ газ вот текст", "газ газ"), "вот текст");
        // case/punctuation-insensitive
        assert_eq!(strip_leading_phrase("GAZ, GAZ! hello", "gaz gaz"), "hello");
        // a few stray tokens (silence hallucinations) before the phrase
        assert_eq!(strip_leading_phrase("э э газ газ текст", "газ газ"), "текст");
        // phrase deeper in the text is dictated content, not the activation
        assert_eq!(
            strip_leading_phrase("текст текст текст текст газ газ", "газ газ"),
            "текст текст текст текст газ газ"
        );
        // no phrase → unchanged
        assert_eq!(strip_leading_phrase("привет мир", "газ газ"), "привет мир");
        // only the phrase → empty
        assert_eq!(strip_leading_phrase("газ газ", "газ газ"), "");
        // empty phrase → unchanged
        assert_eq!(strip_leading_phrase("газ газ текст", ""), "газ газ текст");
        // one-edit ASR slip still strips (fuzzy text match)
        assert_eq!(strip_leading_phrase("газ гаэ текст", "газ газ"), "текст");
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
    fn matcher_partial_hypothesis_immediate() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // Live hypothesis grows word by word — no Commit/pause involved.
        assert!(!m.feed_hypothesis(&[word("hey")], &[]));
        // Full phrase present in the hypothesis — hit immediately.
        assert!(m.feed_hypothesis(&[word("hey")], &[word("dict")]));
    }

    #[test]
    fn matcher_partial_hypothesis_tail_and_noise() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // Noise before the phrase — the tail of the hypothesis is what matters.
        assert!(!m.feed_hypothesis(&[], &[word("blah")]));
        assert!(m.feed_hypothesis(&[word("blah")], &[word("hey"), word("dict")]));
    }

    #[test]
    fn matcher_partial_spans_committed_window() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // "hey" already committed (rolling window), "dict" still live in the
        // hypothesis — the phrase spans both and must still match.
        assert!(!m.feed(&[word("hey")]));
        assert!(m.feed_hypothesis(&[], &[word("dict")]));
    }

    #[test]
    fn matcher_partial_phrase_followed_by_words() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // One streaming snapshot delivers the phrase *plus* the words that
        // follow it — the phrase is no longer at the tail, but must still be
        // caught (otherwise a fast utterance would never activate).
        assert!(m.feed_hypothesis(&[], &[word("hey"), word("dict"), word("Vict.")]));
    }

    #[test]
    fn matcher_partial_unrelated_hypothesis_no_hit() {
        let dir = std::env::temp_dir();
        let mut m = WakeMatcher::new(MatchKind::Wake, "hey dict", false, &dir).unwrap();
        // An unrelated hypothesis must not activate on any position.
        assert!(!m.feed_hypothesis(&[], &[word("hello"), word("world"), word("today")]));
    }

    #[test]
    fn matcher_empty_phrase_rejected() {
        let dir = std::env::temp_dir();
        assert!(WakeMatcher::new(MatchKind::Wake, "   ", false, &dir).is_err());
    }

    #[test]
    fn delete_template_parse() {
        let t = DeleteTemplate::from_template("удали {n} слов").unwrap();
        assert_eq!(t.prefix, vec!["удали".to_string()]);
        assert_eq!(t.suffix, vec!["слов".to_string()]);
        assert_eq!(t.total_words(), 3);
        // Suffix may be empty.
        assert!(DeleteTemplate::from_template("delete {n}").is_ok());
        // Exactly one placeholder.
        assert!(DeleteTemplate::from_template("удали слов").is_err());
        assert!(DeleteTemplate::from_template("удали {n} {n} слов").is_err());
        // Prefix is required.
        assert!(DeleteTemplate::from_template("{n} слов").is_err());
    }

    #[test]
    fn delete_number_words_en_ru_uk() {
        assert_eq!(number_word_value("two"), Some(2));
        assert_eq!(number_word_value("twenty"), Some(20));
        assert_eq!(number_word_value("два"), Some(2));
        assert_eq!(number_word_value("двадцать"), Some(20));
        assert_eq!(number_word_value("чотири"), Some(4));
        assert_eq!(number_word_value("пять"), Some(5)); // uk "п'ять" normalized
        assert_eq!(number_word_value("п'ятнадцять"), None); // raw form, not normalized
        assert_eq!(parse_number_token("2", ""), Some(2));
        assert_eq!(parse_number_token("0", ""), None);
        assert_eq!(parse_number_token("два", "два"), Some(2));
        assert_eq!(parse_number_token("bogus", "bogus"), None);
    }

    #[test]
    fn delete_matcher_feed() {
        let mut m = DeleteWordsMatcher::new("удали {n} слов", 20).unwrap();
        // Prefix only — no hit.
        assert_eq!(m.feed(&[word("удали")]), None);
        // Count + fuzzy suffix ("слова" ≈ "слов", one edit) — hit.
        assert_eq!(m.feed(&[word("два"), word("слова")]), Some(2));
        // Digits work too.
        assert_eq!(m.feed(&[word("удали"), word("3"), word("слов")]), Some(3));
        // English template, number word.
        let mut en = DeleteWordsMatcher::new("delete {n} words", 20).unwrap();
        assert_eq!(
            en.feed(&[word("delete"), word("five"), word("words")]),
            Some(5)
        );
        // Ukrainian number word.
        let mut uk = DeleteWordsMatcher::new("delete {n} words", 20).unwrap();
        assert_eq!(
            uk.feed(&[word("delete"), word("чотири"), word("words")]),
            Some(4)
        );
    }

    #[test]
    fn delete_matcher_rejects_over_max_and_partial() {
        let mut m = DeleteWordsMatcher::new("delete {n} words", 5).unwrap();
        // n > maxWords — silence.
        assert_eq!(
            m.feed(&[word("delete"), word("ten"), word("words")]),
            None
        );
        // Missing count — silence.
        assert_eq!(m.feed(&[word("delete"), word("words")]), None);
        // Unrelated words — silence.
        assert_eq!(m.feed(&[word("hello"), word("world")]), None);
    }

    #[test]
    fn delete_match_transcript_whole_only() {
        assert_eq!(
            match_delete_transcript("удали два слова", "удали {n} слов", 20),
            Some(2)
        );
        assert_eq!(
            match_delete_transcript("удали 3 слов", "удали {n} слов", 20),
            Some(3)
        );
        // Extra words — dictation, not a command.
        assert_eq!(
            match_delete_transcript("привет, удали два слова", "удали {n} слов", 20),
            None
        );
        assert_eq!(
            match_delete_transcript("удали два слова пожалуйста", "удали {n} слов", 20),
            None
        );
        // Over max — None.
        assert_eq!(
            match_delete_transcript("удали десять слов", "удали {n} слов", 5),
            None
        );
        // Bad template — None.
        assert_eq!(match_delete_transcript("удали два", "удали слов", 20), None);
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