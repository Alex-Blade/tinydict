//! Wrapper around tinyasr: model loading, tinylid language detection,
//! transcription (buffer → Transcription → text).

use crate::bundle::ModelPaths;

/// Loaded recognition engine (kept resident, ~120 MiB RAM).
pub struct AsrEngine {
    models: tinyasr::Models,
    lid: Option<tinyasr::lid::Model>,
}

impl AsrEngine {
    /// Loads models from unpacked files.
    ///
    /// `threads` — threads for the large decoding steps (see [`asr_threads`]).
    pub fn load(paths: &ModelPaths, threads: usize) -> Result<Self, String> {
        let asr_bytes = std::fs::read(&paths.asr).map_err(|e| format!("read asr model: {e}"))?;
        let vad_bytes =
            std::fs::read(&paths.vad).map_err(|e| format!("read vad model: {e}"))?;
        let mut models = tinyasr::Models::load(tinyasr::Files {
            asr: &asr_bytes,
            vad: &vad_bytes,
        })
        .map_err(|e| format!("models load: {e}"))?;
        models.set_threads(threads);
        // tinypar is optional: a missing file disables paragraphing.
        let para_bytes = std::fs::read(&paths.para).ok();
        models
            .set_para(para_bytes.as_deref())
            .map_err(|e| format!("tinypar: {e}"))?;

        // tinylid is optional: without it the language always comes from config.
        let lid = std::fs::read(&paths.lid)
            .ok()
            .and_then(|bytes| tinyasr::lid::Model::from_bytes(&bytes).ok())
            .map(|mut m| {
                if let Err(e) = m.set_vad(&vad_bytes) {
                    log::warn!("tinydict: tinylid set_vad: {e} (lid without VAD filter)");
                }
                m
            });
        if lid.is_none() {
            log::warn!("tinydict: tinylid not loaded (auto language detection off)");
        }

        Ok(Self { models, lid })
    }

    /// Languages of the ASR model (codes).
    pub fn languages(&self) -> Vec<String> {
        self.models.langs().into_iter().map(String::from).collect()
    }

    /// The loaded models (read-only) — shared with live wake-word sessions.
    pub fn models(&self) -> &tinyasr::Models {
        &self.models
    }

    /// Number of threads used at load time (for debugging/About).
    pub fn recommended_threads() -> usize {
        asr_threads()
    }

    /// Language detection on the recording (tinylid + speech VAD filter).
    ///
    /// `None` — no speech, the tinylid model is not loaded, or confidence is below the threshold.
    pub fn detect_language(&self, audio: &[f32]) -> Option<&str> {
        let lid = self.lid.as_ref()?;
        if audio.len() < tinyasr::lid::SAMPLE_RATE as usize / 2 {
            return None; // less than half a second — the language cannot be determined
        }
        let speech = lid.speech(audio)?; // None — no speech found
        let probs = lid.predict(&speech, tinyasr::lid::Mode::Fast);
        // Pick the best language AMONG those supported by ASR (en/ru/uk), ignoring
        // "other" and others that `restrict` may have spilled probabilities into.
        let allowed: Vec<&str> = self.models.langs();
        let langs = lid.languages();
        let mut best: Option<(&str, f32)> = None;
        for (i, &p) in probs.iter().enumerate() {
            let Some(l) = langs.get(i) else { continue };
            if !allowed.iter().any(|a| *a == l.as_str()) {
                continue;
            }
            if best.is_none_or(|(_, bp)| p > bp) {
                best = Some((l.as_str(), p));
            }
        }
        match best {
            Some((code, p)) if p >= LID_CONFIDENCE => Some(code),
            _ => None,
        }
    }

    /// Detailed diagnostics of the lid path (for debugging): NoLid / NoSpeech /
    /// Speech(ranges, best_code, best_prob).
    pub fn lid_debug(&self, audio: &[f32]) -> String {
        let Some(lid) = self.lid.as_ref() else {
            return "NoLid".to_string();
        };
        if audio.len() < tinyasr::lid::SAMPLE_RATE as usize / 2 {
            return "TooShort".to_string();
        }
        let Some(speech) = lid.speech(audio) else {
            return "NoSpeech (VAD found no speech)".to_string();
        };
        let probs = lid.predict(&speech, tinyasr::lid::Mode::Fast);
        let langs = lid.languages();
        let mut best: Option<(String, f32)> = None;
        for (i, &p) in probs.iter().enumerate() {
            if let Some(l) = langs.get(i) {
                if best.as_ref().map(|(_, bp)| p > *bp).unwrap_or(true) {
                    best = Some((l.clone(), p));
                }
            }
        }
        match best {
            Some((code, p)) => format!(
                "Speech: {} speech samples, top={} p={p:.3}",
                speech.len(),
                code
            ),
            None => "Speech: no probs".to_string(),
        }
    }

    /// Transcribe 16 kHz mono f32 in a single language. Returns the text.
    pub fn transcribe(&self, audio: &[f32], lang: &str) -> String {
        let tr = tinyasr::Transcription::new(&self.models, audio, &[lang], tinyasr::DEFAULT_BEAM);
        assemble_words(tr)
    }

    /// Transcription returning raw words (for debugging/tests).
    pub fn transcribe_words(&self, audio: &[f32], lang: &str) -> Vec<tinyasr::Word> {
        let tr = tinyasr::Transcription::new(&self.models, audio, &[lang], tinyasr::DEFAULT_BEAM);
        tr.flatten().collect()
    }
}

/// tinylid confidence threshold for accepting a language.
const LID_CONFIDENCE: f32 = 0.5;

/// Stitching Transcription words into text: `join=true` — no space before the word.
fn assemble_words(tr: tinyasr::Transcription) -> String {
    let mut out = String::new();
    for piece in tr {
        for w in piece {
            if !w.join && !out.is_empty() && !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
            out.push_str(w.text.trim());
        }
        if !out.is_empty() {
            out.push(' ');
        }
    }
    out.trim().to_string()
}

/// Recommended number of threads: on macOS — perf cores, otherwise
/// available_parallelism, but no more than 4 (plan: CPU budget).
fn asr_threads() -> usize {
    #[cfg(target_os = "macos")]
    {
        if let Some(n) = sysctl_usize("hw.perflevel0.physicalcpu")
            .or_else(|| sysctl_usize("hw.physicalcpu"))
        {
            return n.max(1);
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(1)
}

#[cfg(target_os = "macos")]
fn sysctl_usize(name: &str) -> Option<usize> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assemble_join_semantics() {
        // Emulate stitching on ready pieces (without models).
        let pieces: Vec<Vec<(String, bool)>> = vec![
            vec![("Hello".into(), false), ("world".into(), false)],
            vec![("Japanese".into(), true), ("text".into(), false)],
        ];
        let mut out = String::new();
        for piece in pieces {
            for (text, join) in piece {
                if !join && !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(&text);
            }
            if !out.is_empty() {
                out.push(' ');
            }
        }
        assert_eq!(out.trim(), "Hello world Japanese text");
    }

    #[test]
    fn threads_in_range() {
        let n = asr_threads();
        assert!((1..=16).contains(&n));
    }
}