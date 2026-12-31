//! HTTP STT API for non-Home-Assistant clients, over the same
//! [`Transcriber`] as the Wyoming server.
//!
//! OpenAI-compatible surface (no async runtime, std-only):
//!
//! * `GET /health` → `{"status": "ok", "languages": [...]}` (open)
//! * `GET /v1/models` → `{"data": [{"id": "tinyasr", ...}]}`
//! * `POST /v1/audio/transcriptions` → `{"text": ..., "language": ..., "duration": ...}`
//!   - `multipart/form-data` with a `file` field (WAV or raw PCM16), plus
//!     optional `language` (`en`/`ru`/`uk`/`auto`) and `model` (ignored)
//!   - or a raw body (`audio/wav` / `audio/pcm` / `application/octet-stream`)
//!     with `?language=` / `?rate=` query parameters.
//!
//! Auth: if a token is configured, `Authorization: Bearer <token>` is
//! required for transcriptions (health/models stay open). TLS is left to a
//! reverse proxy — Wyoming and this API are LAN-trusted by design.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::resample;
use crate::wav;
use crate::wyoming::{Transcriber, pcm_to_f32};

/// HTTP listener configuration.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub bind: SocketAddr,
    pub default_lang: String,
    /// `None` disables auth (with a warning); prefer a token for any
    /// non-loopback bind.
    pub token: Option<String>,
    /// Transcriptions per minute per source IP; 0 = unlimited.
    pub rate_limit_per_min: u32,
    pub max_body_bytes: usize,
    pub max_utterance_secs: u64,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8080".parse().expect("valid default bind"),
            default_lang: "ru".to_string(),
            token: None,
            rate_limit_per_min: 60,
            max_body_bytes: 25 * 1024 * 1024,
            max_utterance_secs: 60,
        }
    }
}

/// Sliding-window per-IP limiter (60 s window).
pub struct RateLimiter {
    limit: u32,
    hits: Mutex<HashMap<std::net::IpAddr, Vec<Instant>>>,
}

impl RateLimiter {
    pub fn new(limit: u32) -> Self {
        Self {
            limit,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// `true` if the request is allowed. Limit 0 disables limiting.
    pub fn allow(&self, ip: std::net::IpAddr) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now = Instant::now();
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let entry = hits.entry(ip).or_default();
        entry.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if entry.len() >= self.limit as usize {
            return false;
        }
        entry.push(now);
        true
    }
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>, // keys lowercased
    body: Vec<u8>,
}

fn read_request(
    reader: &mut BufReader<TcpStream>,
    max_body_bytes: usize,
) -> Result<Request, String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("read request line: {e}"))?;
    if n == 0 {
        return Err("empty request".to_string());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or("bad request line")?.to_string();
    let target = parts.next().ok_or("bad request line")?.to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target, HashMap::new()),
    };
    let mut headers = HashMap::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("read header: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF in headers".to_string());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if line.len() > 8192 {
            return Err("header line too long".to_string());
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err("chunked transfer-encoding is not supported".to_string());
    }
    let body = if method == "POST" {
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .ok_or("POST without Content-Length")?;
        if len > max_body_bytes {
            return Err(format!("body {len} bytes exceeds limit {max_body_bytes}"));
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .map_err(|e| format!("read body: {e}"))?;
        buf
    } else {
        Vec::new()
    };
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), percent_decode(v)))
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Unknown",
    }
}

fn respond(writer: &mut TcpStream, status: u16, body: &[u8]) -> Result<(), String> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    writer
        .write_all(head.as_bytes())
        .map_err(|e| format!("write head: {e}"))?;
    writer
        .write_all(body)
        .map_err(|e| format!("write body: {e}"))?;
    writer.flush().map_err(|e| format!("flush: {e}"))?;
    Ok(())
}

fn respond_json(writer: &mut TcpStream, status: u16, value: Value) -> Result<(), String> {
    let body = serde_json::to_vec(&value).map_err(|e| format!("serialize: {e}"))?;
    respond(writer, status, &body)
}

fn error_json(status: u16, message: &str) -> Value {
    json!({ "error": { "message": message, "type": "invalid_request_error", "code": status } })
}

fn check_auth(config: &HttpConfig, request: &Request) -> bool {
    let Some(token) = &config.token else {
        return true;
    };
    request
        .headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| t == token)
}

/// One multipart part: text fields have `filename: None`, files have data.
struct Part {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

fn disposition_param(disposition: &str, key: &str) -> Option<String> {
    for segment in disposition.split(';') {
        let segment = segment.trim();
        if let Some((k, v)) = segment.split_once('=') {
            if k.trim() == key {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

fn parse_multipart(body: &[u8], boundary: &str) -> Result<Vec<Part>, String> {
    let delimiter = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = find_subslice(&body[start..], &delimiter) {
        let part_start = start + rel + delimiter.len();
        // Trailing `--` marks the end.
        if body[part_start..].starts_with(b"--") {
            break;
        }
        let next =
            find_subslice(&body[part_start..], &delimiter).ok_or("unterminated multipart part")?;
        let raw = &body[part_start..part_start + next];
        let raw = raw.strip_prefix(b"\r\n").unwrap_or(raw);
        let raw = raw.strip_suffix(b"\r\n").unwrap_or(raw);
        let Some(sep) = find_subslice(raw, b"\r\n\r\n") else {
            return Err("multipart part without header separator".to_string());
        };
        let headers = String::from_utf8_lossy(&raw[..sep]);
        let data = &raw[sep + 4..];
        let mut name = None;
        let mut filename = None;
        for line in headers.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    name = disposition_param(v, "name");
                    filename = disposition_param(v, "filename");
                }
            }
        }
        let Some(name) = name else {
            return Err("multipart part without a name".to_string());
        };
        parts.push(Part {
            name,
            filename,
            data: data.to_vec(),
        });
        start = part_start + next;
    }
    if parts.is_empty() {
        return Err("no multipart parts".to_string());
    }
    Ok(parts)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
        .filter(|_| !needle.is_empty())
}

/// Decodes WAV (RIFF magic) or raw PCM16 LE mono into 16 kHz f32.
pub fn decode_audio_bytes(bytes: &[u8], raw_rate: u32) -> Result<Vec<f32>, String> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        let wav = wav::decode_wav(bytes)?;
        if wav.sample_rate == 16_000 {
            return Ok(wav.samples);
        }
        return Ok(resample::resample(&wav.samples, wav.sample_rate, 16_000));
    }
    if raw_rate == 0 {
        return Err("raw PCM needs a rate (query ?rate=16000)".to_string());
    }
    let samples = pcm_to_f32(bytes, 2, 1)?;
    if raw_rate == 16_000 {
        Ok(samples)
    } else {
        Ok(resample::resample(&samples, raw_rate, 16_000))
    }
}

fn handle_transcription(
    writer: &mut TcpStream,
    request: Request,
    transcriber: &dyn Transcriber,
    config: &HttpConfig,
) -> Result<(), String> {
    let (audio_bytes, raw_rate, requested_lang) = if request
        .headers
        .get("content-type")
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("multipart/form-data"))
    {
        let Some(boundary) = request
            .headers
            .get("content-type")
            .and_then(|v| {
                v.split(';')
                    .find_map(|seg| seg.trim().strip_prefix("boundary=").map(str::to_string))
            })
            .map(|b| b.trim_matches('"').to_string())
        else {
            respond_json(writer, 400, error_json(400, "missing multipart boundary"))?;
            return Ok(());
        };
        let parts = match parse_multipart(&request.body, &boundary) {
            Ok(p) => p,
            Err(e) => {
                respond_json(writer, 400, error_json(400, &format!("bad multipart: {e}")))?;
                return Ok(());
            }
        };
        let mut file: Option<Vec<u8>> = None;
        let mut lang: Option<String> = None;
        for part in parts {
            match part.name.as_str() {
                "file" if part.filename.is_some() => file = Some(part.data),
                "language" => lang = Some(String::from_utf8_lossy(&part.data).into_owned()),
                _ => {} // `model` and anything else is ignored
            }
        }
        let Some(file) = file else {
            respond_json(writer, 400, error_json(400, "missing 'file' field"))?;
            return Ok(());
        };
        (file, 16_000, lang)
    } else {
        let rate = request
            .query
            .get("rate")
            .and_then(|v| v.parse().ok())
            .unwrap_or(16_000);
        (
            request.body.clone(),
            rate,
            request.query.get("language").cloned(),
        )
    };

    let audio = match decode_audio_bytes(&audio_bytes, raw_rate) {
        Ok(a) => a,
        Err(e) => {
            respond_json(writer, 400, error_json(400, &format!("bad audio: {e}")))?;
            return Ok(());
        }
    };
    if audio.is_empty() {
        respond_json(writer, 400, error_json(400, "empty audio"))?;
        return Ok(());
    }
    let duration = audio.len() as f64 / 16_000.0;
    if duration > config.max_utterance_secs as f64 {
        respond_json(
            writer,
            413,
            error_json(
                413,
                &format!("audio exceeds {} s", config.max_utterance_secs),
            ),
        )?;
        return Ok(());
    }
    let requested = requested_lang
        .as_deref()
        .filter(|l| *l != "auto")
        .map(str::to_owned);
    let lang = crate::wyoming::pick_language(
        transcriber,
        &audio,
        requested.as_deref(),
        &config.default_lang,
    );
    let text = transcriber.transcribe(&audio, &lang);
    let preview: String = text.chars().take(80).collect();
    log::info!("tinydict-http: transcript ({lang}, {duration:.2} s) -> {preview:?}");
    respond_json(
        writer,
        200,
        json!({ "text": text, "language": lang, "duration": duration }),
    )
}

fn handle_connection(
    stream: TcpStream,
    transcriber: Arc<dyn Transcriber>,
    config: &HttpConfig,
    limiter: Arc<RateLimiter>,
) -> Result<(), String> {
    let peer = stream
        .peer_addr()
        .map(|a| a.ip())
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|e| format!("clone stream: {e}"))?,
    );
    let mut writer = stream;
    let request = read_request(&mut reader, config.max_body_bytes)?;
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health") => respond_json(
            &mut writer,
            200,
            json!({ "status": "ok", "languages": transcriber.languages() }),
        ),
        ("GET", "/v1/models") => respond_json(
            &mut writer,
            200,
            json!({ "data": [{ "id": "tinyasr", "object": "model", "owned_by": "tinydict", "languages": transcriber.languages() }] }),
        ),
        ("POST", "/v1/audio/transcriptions") => {
            if !check_auth(config, &request) {
                respond_json(
                    &mut writer,
                    401,
                    error_json(401, "invalid or missing Bearer token"),
                )?;
                return Ok(());
            }
            if !limiter.allow(peer) {
                respond_json(
                    &mut writer,
                    429,
                    error_json(429, "rate limit exceeded (per-minute, per IP)"),
                )?;
                return Ok(());
            }
            handle_transcription(&mut writer, request, transcriber.as_ref(), config)
        }
        _ => respond_json(
            &mut writer,
            404,
            error_json(404, "unknown endpoint (try POST /v1/audio/transcriptions)"),
        ),
    }
}

/// Runs the HTTP server forever. One thread per connection; decoding is
/// serialized through the shared [`Transcriber`].
pub fn serve_http(transcriber: Arc<dyn Transcriber>, config: HttpConfig) -> Result<(), String> {
    let listener =
        TcpListener::bind(config.bind).map_err(|e| format!("bind {}: {e}", config.bind))?;
    if config.token.is_none() {
        log::warn!(
            "tinydict-http: no token configured — transcription endpoint is unauthenticated"
        );
    }
    log::info!(
        "tinydict-http: listening on {} (default lang: {}, max body: {} bytes, rate limit: {}/min)",
        config.bind,
        config.default_lang,
        config.max_body_bytes,
        config.rate_limit_per_min
    );
    let limiter = Arc::new(RateLimiter::new(config.rate_limit_per_min));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let transcriber = Arc::clone(&transcriber);
                let config = config.clone();
                let limiter = Arc::clone(&limiter);
                std::thread::spawn(move || {
                    if let Err(e) = handle_connection(stream, transcriber, &config, limiter) {
                        log::warn!("tinydict-http: connection error: {e}");
                    }
                });
            }
            Err(e) => log::warn!("tinydict-http: accept error: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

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

    fn test_config() -> HttpConfig {
        HttpConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            token: None,
            max_body_bytes: 1024 * 1024,
            ..Default::default()
        }
    }

    #[test]
    fn rate_limiter_blocks_after_limit() {
        let limiter = RateLimiter::new(2);
        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        assert!(limiter.allow(ip));
        assert!(limiter.allow(ip));
        assert!(!limiter.allow(ip));
        assert!(RateLimiter::new(0).allow(ip));
    }

    #[test]
    fn multipart_parses_file_and_language() {
        let body = b"--B\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nuk\r\n--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nWAVDATA\r\n--B--\r\n";
        let parts = parse_multipart(body, "B").unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name, "language");
        assert_eq!(String::from_utf8_lossy(&parts[0].data), "uk");
        assert_eq!(parts[1].name, "file");
        assert_eq!(parts[1].filename.as_deref(), Some("a.wav"));
        assert_eq!(parts[1].data, b"WAVDATA");
    }

    #[test]
    fn decode_audio_raw_pcm_16k() {
        let samples = decode_audio_bytes(&[0, 0, 255, 127], 16_000).unwrap();
        assert_eq!(samples.len(), 2);
        assert!((samples[1] - 32767.0 / 32768.0).abs() < 1e-6);
    }

    #[test]
    fn decode_audio_wav_roundtrip() {
        let dir = std::env::temp_dir().join("tinydict-http-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.wav");
        wav::write_wav(&path, &[0.0, 0.5, -0.5], 16_000).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let samples = decode_audio_bytes(&bytes, 16_000).unwrap();
        assert_eq!(samples.len(), 3);
        assert!((samples[1] - 0.5).abs() < 1e-3);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn send_and_read(mut client: TcpStream, raw: &[u8]) -> (u16, Vec<u8>) {
        client.write_all(raw).unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf);
        let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = text.split("\r\n\r\n").nth(1).unwrap().as_bytes().to_vec();
        (status, body)
    }

    #[test]
    fn health_and_models_are_open() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(
                stream,
                mock(),
                &test_config(),
                Arc::new(RateLimiter::new(0)),
            )
            .unwrap();
        });
        let client = TcpStream::connect(addr).unwrap();
        let (status, body) = send_and_read(client, b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("\"status\":\"ok\""));
        server.join().unwrap();
        // Second request on a fresh connection.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(
                stream,
                mock(),
                &test_config(),
                Arc::new(RateLimiter::new(0)),
            )
            .unwrap();
        });
        let client = TcpStream::connect(addr).unwrap();
        let (status, body) = send_and_read(client, b"GET /v1/models HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("\"id\":\"tinyasr\""));
        server.join().unwrap();
    }

    #[test]
    fn transcription_multipart_and_auth() {
        let mut config = test_config();
        config.token = Some("secret".to_string());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = config.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, mock(), &cfg, Arc::new(RateLimiter::new(0))).unwrap();
        });
        let client = TcpStream::connect(addr).unwrap();
        // No token -> 401.
        let body = b"--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\n\x00\x00\x00\x00\r\n--B--\r\n";
        let req = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: x\r\nContent-Type: multipart/form-data; boundary=B\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut raw = req.into_bytes();
        raw.extend_from_slice(body);
        let (status, _) = send_and_read(client, &raw);
        assert_eq!(status, 401);
        server.join().unwrap();

        // With token -> 200.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = config.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, mock(), &cfg, Arc::new(RateLimiter::new(0))).unwrap();
        });
        let client = TcpStream::connect(addr).unwrap();
        let req = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret\r\nContent-Type: multipart/form-data; boundary=B\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut raw = req.into_bytes();
        raw.extend_from_slice(body);
        let (status, body_out) = send_and_read(client, &raw);
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body_out).contains("\"text\":\"hello\""));
        server.join().unwrap();
    }
}
