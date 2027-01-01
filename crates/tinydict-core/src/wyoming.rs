//! Wyoming STT service: passive TCP server for Home Assistant.
//!
//! Accepts Wyoming events (`describe` / `transcribe` / `audio-start` /
//! `audio-chunk` / `audio-stop`) and answers with `info` / `transcript`.
//! The server never touches a microphone or a dictation engine: audio comes
//! from the client (HA satellite), text goes back as JSON. Decoding is
//! serialized through a [`Transcriber`] (see [`TinyAsrTranscriber`]).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::asr::AsrEngine;
use crate::resample;

/// Any speech-to-text backend the Wyoming server can drive.
///
/// `transcribe` receives 16 kHz mono f32 and returns the text. `detect_language`
/// is best-effort (tinylid): `None` when the language cannot be determined.
pub trait Transcriber: Send + Sync {
    fn transcribe(&self, audio: &[f32], lang: &str) -> String;
    fn languages(&self) -> Vec<String>;
    fn detect_language(&self, audio: &[f32]) -> Option<String>;
}

/// [`Transcriber`] backed by [`AsrEngine`].
///
/// Decoding is serialized with a mutex: thread-safety of `tinyasr::Models`
/// for concurrent calls is not assumed, and HA sends one utterance at a time
/// anyway.
pub struct TinyAsrTranscriber {
    engine: Mutex<AsrEngine>,
}

impl TinyAsrTranscriber {
    pub fn new(engine: AsrEngine) -> Self {
        Self {
            engine: Mutex::new(engine),
        }
    }
}

impl Transcriber for TinyAsrTranscriber {
    fn transcribe(&self, audio: &[f32], lang: &str) -> String {
        let Ok(engine) = self.engine.lock() else {
            log::warn!("tinydict-wyoming: engine lock poisoned");
            return String::new();
        };
        engine.transcribe(audio, lang)
    }

    fn languages(&self) -> Vec<String> {
        let Ok(engine) = self.engine.lock() else {
            return Vec::new();
        };
        engine.languages()
    }

    fn detect_language(&self, audio: &[f32]) -> Option<String> {
        let engine = self.engine.lock().ok()?;
        engine.detect_language(audio).map(str::to_owned)
    }
}

/// Server configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    /// Fallback language when the client sends none and detection fails.
    pub default_lang: String,
    /// Utterances longer than this are dropped (connection closed).
    pub max_utterance_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:10300".parse().expect("valid default bind"),
            default_lang: "ru".to_string(),
            max_utterance_secs: 60,
        }
    }
}

/// One Wyoming event: header fields merged with any `data` payload, plus the
/// binary `payload` (PCM for `audio-chunk`).
struct WyomingEvent {
    ty: String,
    data: Value,
    payload: Vec<u8>,
}

/// Reads one event. Returns `Ok(None)` on clean EOF.
fn read_event<R: Read>(reader: &mut BufReader<R>) -> Result<Option<WyomingEvent>, String> {
    let mut line = Vec::new();
    let n = reader
        .read_until(b'\n', &mut line)
        .map_err(|e| format!("read header: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    let header: Value = serde_json::from_slice(&line).map_err(|e| format!("parse header: {e}"))?;
    let ty = header
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "header missing \"type\"".to_string())?
        .to_string();
    let data_length = header
        .get("data_length")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let payload_length = header
        .get("payload_length")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    let mut data = header.clone();
    if data_length > 0 {
        let mut buf = vec![0u8; data_length];
        reader
            .read_exact(&mut buf)
            .map_err(|e| format!("read data: {e}"))?;
        if let Ok(extra) = serde_json::from_slice::<Value>(&buf) {
            if let (Value::Object(h), Value::Object(e)) = (&mut data, extra) {
                for (k, v) in e {
                    h.insert(k, v);
                }
            }
        }
    }
    let mut payload = vec![0u8; payload_length];
    if payload_length > 0 {
        reader
            .read_exact(&mut payload)
            .map_err(|e| format!("read payload: {e}"))?;
    }
    Ok(Some(WyomingEvent { ty, data, payload }))
}

/// Writes one event: JSON header line, then optional `data`, then `payload`.
fn write_event<W: Write>(
    writer: &mut W,
    ty: &str,
    data: Option<Value>,
    payload: Option<&[u8]>,
) -> Result<(), String> {
    let header = json!({
        "type": ty,
        "data_length": data.as_ref().map(|d| serde_json::to_vec(d).map(|v| v.len() as u64).unwrap_or(0)).unwrap_or(0),
        "payload_length": payload.map(|p| p.len() as u64).unwrap_or(0),
    });
    let mut line = serde_json::to_vec(&header).map_err(|e| format!("serialize header: {e}"))?;
    line.push(b'\n');
    writer
        .write_all(&line)
        .map_err(|e| format!("write header: {e}"))?;
    if let Some(d) = data {
        let bytes = serde_json::to_vec(&d).map_err(|e| format!("serialize data: {e}"))?;
        writer
            .write_all(&bytes)
            .map_err(|e| format!("write data: {e}"))?;
    }
    if let Some(p) = payload {
        writer
            .write_all(p)
            .map_err(|e| format!("write payload: {e}"))?;
    }
    writer.flush().map_err(|e| format!("flush: {e}"))?;
    Ok(())
}

/// `info` payload advertising this server as an ASR program.
fn info_payload(transcriber: &dyn Transcriber) -> Value {
    json!({
        "asr": [{
            "name": "tinyasr",
            "description": "TinyASR speech-to-text (en/ru/uk)",
            "attribution": {
                "name": "TinyASR",
                "url": "https://huggingface.co/TelegramMessenger/TinyASR",
            },
            "installed": true,
            "version": "0.1.0",
            "supports_transcript_streaming": false,
            "requires_external_vad": true,
            "models": [{
                "name": "en-ru-uk",
                "description": "TinyASR en-ru-uk model",
                "attribution": {
                    "name": "TinyASR",
                    "url": "https://huggingface.co/TelegramMessenger/TinyASR",
                },
                "installed": true,
                "languages": transcriber.languages(),
                "version": "0.1.0",
            }],
        }],
    })
}

/// Picks the language for a transcription: explicit request (if supported),
/// then detection, then the configured default, then the first advertised one.
fn pick_language(
    transcriber: &dyn Transcriber,
    audio: &[f32],
    requested: Option<&str>,
    default: &str,
) -> String {
    let languages = transcriber.languages();
    if let Some(lang) = requested {
        if languages.iter().any(|l| l == lang) {
            return lang.to_string();
        }
    }
    if let Some(lang) = transcriber.detect_language(audio) {
        if languages.iter().any(|l| *l == lang) {
            return lang;
        }
    }
    if languages.iter().any(|l| l == default) {
        return default.to_string();
    }
    languages
        .into_iter()
        .next()
        .unwrap_or_else(|| default.to_string())
}

/// Decodes raw PCM frames (little-endian) into mono f32 in [-1, 1].
///
/// Width 1 is unsigned 8-bit (WAV convention), widths 2 and 4 are signed.
/// Multi-channel frames are averaged (downmixed).
pub fn pcm_to_f32(payload: &[u8], width: usize, channels: usize) -> Result<Vec<f32>, String> {
    if width == 0 || channels == 0 {
        return Err("invalid pcm width/channels".to_string());
    }
    let frame_bytes = width * channels;
    if payload.len() % frame_bytes != 0 {
        return Err(format!(
            "pcm payload {} bytes is not a multiple of frame size {frame_bytes}",
            payload.len()
        ));
    }
    let sample = |bytes: &[u8]| -> Result<f32, String> {
        match width {
            1 => Ok(((bytes[0] as f32 - 128.0) / 128.0).clamp(-1.0, 1.0)),
            2 => {
                let v = i16::from_le_bytes([bytes[0], bytes[1]]);
                Ok(v as f32 / 32768.0)
            }
            4 => {
                let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                Ok(v as f32 / 2147483648.0)
            }
            w => Err(format!("unsupported pcm width: {w}")),
        }
    };
    let mut out = Vec::with_capacity(payload.len() / frame_bytes);
    for frame in payload.chunks_exact(frame_bytes) {
        let mut acc = 0.0f32;
        for ch in 0..channels {
            acc += sample(&frame[ch * width..(ch + 1) * width])?;
        }
        out.push(acc / channels as f32);
    }
    Ok(out)
}

fn data_u32(data: &Value, key: &str) -> Option<u32> {
    data.get(key).and_then(Value::as_u64).map(|v| v as u32)
}

fn data_usize(data: &Value, key: &str) -> Option<usize> {
    data.get(key).and_then(Value::as_u64).map(|v| v as usize)
}

/// Handles one client connection until EOF or a fatal error.
pub(crate) fn handle_connection(
    stream: TcpStream,
    transcriber: Arc<dyn Transcriber>,
    config: &ServerConfig,
) -> Result<(), String> {
    let mut writer = stream
        .try_clone()
        .map_err(|e| format!("clone stream: {e}"))?;
    let mut reader = BufReader::new(stream);

    let mut requested_lang: Option<String> = None;
    let mut rate: Option<u32> = None;
    let mut width: Option<usize> = None;
    let mut channels: Option<usize> = None;
    let mut samples: Vec<f32> = Vec::new();

    loop {
        let Some(event) = read_event(&mut reader)? else {
            return Ok(());
        };
        match event.ty.as_str() {
            "describe" => {
                write_event(
                    &mut writer,
                    "info",
                    Some(info_payload(transcriber.as_ref())),
                    None,
                )?;
            }
            "transcribe" => {
                requested_lang = event
                    .data
                    .get("language")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                rate = None;
                width = None;
                channels = None;
                samples.clear();
            }
            "audio-start" => {
                rate = data_u32(&event.data, "rate").or(rate);
                width = data_usize(&event.data, "width").or(width);
                channels = data_usize(&event.data, "channels").or(channels);
                samples.clear();
            }
            "audio-chunk" => {
                let Some(rate) = data_u32(&event.data, "rate").or(rate) else {
                    log::warn!("tinydict-wyoming: audio-chunk without rate");
                    continue;
                };
                let Some(width) = data_usize(&event.data, "width").or(width) else {
                    log::warn!("tinydict-wyoming: audio-chunk without width");
                    continue;
                };
                let channels = data_usize(&event.data, "channels")
                    .or(channels)
                    .unwrap_or(1);
                let chunk = match pcm_to_f32(&event.payload, width, channels) {
                    Ok(c) => c,
                    Err(e) => {
                        log::warn!("tinydict-wyoming: {e}");
                        return Err(e);
                    }
                };
                samples.extend(chunk);
                if rate > 0 && samples.len() as f64 / rate as f64 > config.max_utterance_secs as f64
                {
                    log::warn!(
                        "tinydict-wyoming: utterance exceeds {} s, dropping connection",
                        config.max_utterance_secs
                    );
                    return Err("utterance too long".to_string());
                }
            }
            "audio-stop" => {
                let audio = if rate == Some(16_000) || samples.is_empty() {
                    samples.clone()
                } else if let Some(rate) = rate {
                    resample::resample(&samples, rate, 16_000)
                } else {
                    samples.clone()
                };
                let lang = pick_language(
                    transcriber.as_ref(),
                    &audio,
                    requested_lang.as_deref(),
                    &config.default_lang,
                );
                let text = if audio.is_empty() {
                    String::new()
                } else {
                    transcriber.transcribe(&audio, &lang)
                };
                let preview: String = text.chars().take(80).collect();
                log::info!(
                    "tinydict-wyoming: transcript ({lang}, {:.2} s) -> {preview:?}",
                    audio.len() as f64 / 16_000.0,
                );
                write_event(
                    &mut writer,
                    "transcript",
                    Some(json!({ "text": text, "language": lang })),
                    None,
                )?;
                requested_lang = None;
                rate = None;
                width = None;
                channels = None;
                samples.clear();
            }
            _ => {
                // Unknown events are dropped, per the Wyoming spec.
            }
        }
    }
}

/// Runs the Wyoming server forever. One thread per connection; decoding is
/// serialized through the shared [`Transcriber`].
pub fn serve(transcriber: Arc<dyn Transcriber>, config: ServerConfig) -> Result<(), String> {
    let listener =
        TcpListener::bind(config.bind).map_err(|e| format!("bind {}: {e}", config.bind))?;
    log::info!(
        "tinydict-wyoming: listening on {} (default lang: {}, max utterance: {} s)",
        config.bind,
        config.default_lang,
        config.max_utterance_secs
    );
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let transcriber = Arc::clone(&transcriber);
                let config = config.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle_connection(stream, transcriber, &config) {
                        log::warn!("tinydict-wyoming: connection error: {e}");
                    }
                });
            }
            Err(e) => log::warn!("tinydict-wyoming: accept error: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;

    struct MockTranscriber {
        languages: Vec<String>,
        detect: Option<String>,
    }

    impl Transcriber for MockTranscriber {
        fn transcribe(&self, _audio: &[f32], _lang: &str) -> String {
            "hello".to_string()
        }
        fn languages(&self) -> Vec<String> {
            self.languages.clone()
        }
        fn detect_language(&self, _audio: &[f32]) -> Option<String> {
            self.detect.clone()
        }
    }

    fn mock() -> Arc<dyn Transcriber> {
        Arc::new(MockTranscriber {
            languages: vec!["en".into(), "ru".into(), "uk".into()],
            detect: Some("ru".into()),
        })
    }

    #[test]
    fn pcm_i16_and_downmix() {
        // 0, 32767, -32768
        let bytes = [0u8, 0, 255, 127, 0, 128];
        let out = pcm_to_f32(&bytes, 2, 1).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], 0.0);
        assert!((out[1] - 32767.0 / 32768.0).abs() < 1e-6);
        assert_eq!(out[2], -1.0);
        // Stereo frame: 32767 and -32768 average to ~0.
        let stereo = pcm_to_f32(&[255, 127, 0, 128], 2, 2).unwrap();
        assert_eq!(stereo.len(), 1);
        assert!(stereo[0].abs() < 1e-4);
    }

    #[test]
    fn pcm_u8_unsigned() {
        let out = pcm_to_f32(&[128, 255, 0], 1, 1).unwrap();
        assert_eq!(out[0], 0.0);
        assert!((out[1] - 127.0 / 128.0).abs() < 1e-6);
        assert_eq!(out[2], -1.0);
    }

    #[test]
    fn pcm_bad_width_and_alignment() {
        assert!(pcm_to_f32(&[0, 0, 0], 2, 1).is_err());
        assert!(pcm_to_f32(&[0], 3, 1).is_err());
        assert!(pcm_to_f32(&[0], 0, 1).is_err());
    }

    #[test]
    fn event_roundtrip_with_data_and_payload() {
        let mut buf = Cursor::new(Vec::new());
        write_event(
            &mut buf,
            "audio-chunk",
            Some(json!({ "rate": 16000, "width": 2, "channels": 1 })),
            Some(&[1, 2, 3, 4]),
        )
        .unwrap();
        let mut reader = BufReader::new(Cursor::new(buf.into_inner()));
        let event = read_event(&mut reader).unwrap().unwrap();
        assert_eq!(event.ty, "audio-chunk");
        assert_eq!(event.data["rate"], 16000);
        assert_eq!(event.payload, vec![1, 2, 3, 4]);
    }

    #[test]
    fn info_advertises_asr_program() {
        let info = info_payload(mock().as_ref());
        let asr = &info["asr"];
        assert_eq!(asr.as_array().unwrap().len(), 1);
        assert_eq!(asr[0]["name"], "tinyasr");
        assert_eq!(asr[0]["supports_transcript_streaming"], false);
        assert_eq!(asr[0]["requires_external_vad"], true);
        let model = &asr[0]["models"][0];
        assert_eq!(model["languages"], json!(["en", "ru", "uk"]));
        assert_eq!(model["installed"], true);
    }

    #[test]
    fn language_pick_prefers_supported_request() {
        let t = mock();
        assert_eq!(pick_language(t.as_ref(), &[], Some("uk"), "en"), "uk");
        // Unsupported request falls back to detection.
        assert_eq!(pick_language(t.as_ref(), &[], Some("de"), "en"), "ru");
    }

    #[test]
    fn connection_describe_and_transcribe() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let transcriber = mock();
        let config = ServerConfig::default();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, transcriber, &config).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        write_event(&mut client, "describe", None, None).unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let info = read_event(&mut reader).unwrap().unwrap();
        assert_eq!(info.ty, "info");
        assert_eq!(info.data["asr"][0]["name"], "tinyasr");

        // One 16 kHz frame of silence (2 samples).
        write_event(
            &mut client,
            "transcribe",
            Some(json!({ "language": "ru" })),
            None,
        )
        .unwrap();
        write_event(
            &mut client,
            "audio-start",
            Some(json!({ "rate": 16000, "width": 2, "channels": 1 })),
            None,
        )
        .unwrap();
        write_event(
            &mut client,
            "audio-chunk",
            Some(json!({ "rate": 16000, "width": 2, "channels": 1 })),
            Some(&[0, 0, 0, 0]),
        )
        .unwrap();
        write_event(&mut client, "audio-stop", None, None).unwrap();
        let transcript = read_event(&mut reader).unwrap().unwrap();
        assert_eq!(transcript.ty, "transcript");
        assert_eq!(transcript.data["text"], "hello");
        assert_eq!(transcript.data["language"], "ru");
        // Both handles must be dropped: `reader` holds a clone of the socket,
        // so dropping only `client` would leave the server waiting for EOF.
        drop(reader);
        drop(client);
        server.join().unwrap();
    }
}
