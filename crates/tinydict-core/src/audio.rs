//! Microphone capture via cpal 0.18: device → native config →
//! f32 mono buffer → (if needed) resample to 16 kHz.
//!
//! Plan: first try the native 16 kHz config (if supported),
//! otherwise capture at the native rate + our own windowed-sinc resampler.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::resample::{downmix_to_mono, resample};
use crate::wav;

/// Diagnostic: when `TINYDICT_DUMP_AUDIO` is set to a directory, write the raw
/// captured mono buffer (native rate, before resampling) to a WAV there. Lets us
/// inspect what the input device actually delivered when a transcript is garbage.
fn dump_captured_audio(samples: &[f32], rate: u32) {
    let Ok(dir) = std::env::var("TINYDICT_DUMP_AUDIO") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    if std::fs::create_dir_all(&dir).is_err() {
        log::warn!("tinydict: audio dump: cannot create {dir:?}");
        return;
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("capture-{ms}-{rate}hz.wav"));
    match wav::write_wav(&path, samples, rate) {
        Ok(()) => log::info!(
            "tinydict: dumped captured audio ({:.2} s @ {rate} Hz, rms/peak below) to {}",
            samples.len() as f64 / f64::from(rate),
            path.display()
        ),
        Err(e) => log::warn!("tinydict: audio dump failed: {e}"),
    }
}

/// Short info about a microphone for the list in settings.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MicInfo {
    pub name: String,
    pub is_default: bool,
}

/// List of input devices (name + "default" flag).
pub fn list_input_mics() -> Vec<MicInfo> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .map(|d| device_name(&d));
    let mut out = Vec::new();
    if let Ok(devices) = host.input_devices() {
        for dev in devices {
            let name = device_name(&dev);
            out.push(MicInfo {
                is_default: default_name.as_deref() == Some(name.as_str()),
                name,
            });
        }
    }
    log::info!(
        "tinydict: list_input_mics: devices={}, default={:?}",
        out.len(),
        default_name
    );
    out
}

fn device_name(dev: &cpal::Device) -> String {
    dev.description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| dev.to_string())
}

/// Recording parameters.
pub struct RecordParams<'a> {
    /// "default" / None → the default device; otherwise — an exact name.
    pub device: Option<&'a str>,
    /// Hard limit on recording length, seconds (guard from the plan).
    pub max_secs: u32,
    /// External stop flag (hold-end / cancel / limit).
    pub stop: Arc<AtomicBool>,
    /// Optional tap: every captured mono chunk (native rate) is also pushed
    /// here (best effort — the audio callback never blocks; over-capacity
    /// drops the oldest chunk). Used by the wake-word stop monitor.
    pub tap: Option<Arc<ChunkBuf>>,
    /// Raw mono audio (at `pre_roll_rate`) captured by the wake listener just
    /// before the phrase fired. Prepending it keeps the words spoken right after
    /// the phrase (which the listener session would otherwise swallow) in the
    /// recording. Empty for manual/hotkey recordings.
    pub pre_roll: Vec<f32>,
    /// Sample rate of `pre_roll` (resampled to the recording's native rate if
    /// it differs). Ignored when `pre_roll` is empty.
    pub pre_roll_rate: u32,
}

/// One captured chunk for the tap: mono samples at the native device rate.
#[derive(Debug, Clone)]
pub struct TapChunk {
    pub rate: u32,
    pub samples: Vec<f32>,
}

/// A chunk buffer shared between the audio callback and a consumer thread
/// (wake listener / stop monitor): `push` never blocks (the oldest chunk is
/// dropped when the buffer is full), `drain` takes everything at once.
pub struct ChunkBuf {
    inner: Mutex<std::collections::VecDeque<TapChunk>>,
    cap: usize,
}

impl ChunkBuf {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(std::collections::VecDeque::with_capacity(cap)),
            cap: cap.max(1),
        })
    }

    /// Push a chunk from the audio callback (never blocks; drops old data).
    pub fn push(&self, rate: u32, samples: Vec<f32>) {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= self.cap {
            q.pop_front();
        }
        q.push_back(TapChunk { rate, samples });
    }

    /// Take all pending chunks.
    pub fn drain(&self) -> Vec<TapChunk> {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q).into_iter().collect()
    }
}

/// Input device + config choice shared by recording and the wake listener:
/// first try a native 16 kHz config, otherwise the device default.
pub fn choose_input(
    device: Option<&str>,
) -> Result<(cpal::Device, u32, u16, SampleFormat), String> {
    let host = cpal::default_host();
    let device = pick_device(&host, device)?;
    let mut chosen: Option<(u32, u16, SampleFormat)> = None; // (rate, channels, format)
    if let Ok(configs) = device.supported_input_configs() {
        for range in configs {
            if let Some(cfg) = range.try_with_sample_rate(16_000) {
                chosen = Some((16_000, cfg.channels(), cfg.sample_format()));
                break;
            }
        }
    }
    let (native_rate, channels, format) = match chosen {
        Some(c) => c,
        None => {
            let cfg = device
                .default_input_config()
                .map_err(|e| format!("no input config: {e}"))?;
            (cfg.sample_rate(), cfg.channels(), cfg.sample_format())
        }
    };
    Ok((device, native_rate, channels, format))
}

/// Brief (~300 ms) input stream used at startup to trigger the macOS
/// microphone TCC prompt before any hotkey/recording event. Opening and
/// playing an input stream with `NSMicrophoneUsageDescription` present
/// is what makes macOS show the prompt; a denied mic then surfaces as
/// silence on the first recording (see engine's rms check).
/// Returns Ok even if no frames arrive (denied mics still build), but
/// reports the frame count in the log.
pub fn probe_microphone(device: Option<&str>) -> Result<(), String> {
    let (dev, rate, channels, format) = choose_input(device)?;
    let cfg = cpal::StreamConfig {
        channels,
        sample_rate: rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let frames = Arc::new(AtomicU32::new(0));
    let cb_frames = frames.clone();
    let stream = dev
        .build_input_stream_raw(
            cfg,
            format,
            move |data: &cpal::Data, _| {
                cb_frames.fetch_add(data.len() as u32, Ordering::Relaxed);
            },
            |_| {},
            Some(Duration::from_secs(2)),
        )
        .map_err(|e| format!("probe stream build: {e}"))?;
    stream.play().map_err(|e| format!("probe stream play: {e}"))?;
    std::thread::sleep(Duration::from_millis(300));
    drop(stream);
    let n = frames.load(Ordering::Relaxed);
    log::info!(
        "tinydict: microphone probe: {rate} Hz, {channels} ch, {format:?}, frames={n}"
    );
    if n == 0 {
        log::warn!(
            "tinydict: microphone probe: no frames in 300 ms — microphone \
             permission may be denied"
        );
    }
    Ok(())
}

/// Record until `stop` or `max_secs`. Returns (16 kHz mono f32, native rate).
///
/// Device errors during recording (switching/disconnecting) are handled
/// gracefully: we return what has already been recorded; if nothing was recorded — `Err`.
pub fn record(params: RecordParams) -> Result<(Vec<f32>, u32), String> {
    let (device, native_rate, channels, format) = choose_input(params.device)?;
    log::info!(
        "tinydict: recording: config {} Hz, {} ch., {:?} ({})",
        native_rate,
        channels,
        format,
        if native_rate == 16_000 {
            "native 16 kHz"
        } else {
            "device default"
        }
    );

    let stream_config = cpal::StreamConfig {
        channels,
        sample_rate: native_rate,
        buffer_size: cpal::BufferSize::Default,
    };

    let buffer: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    // Prepend the wake listener's pre-roll (the words spoken right after the
    // phrase). Done before the stream plays, so live capture appends after it.
    if !params.pre_roll.is_empty() {
        let pre = if params.pre_roll_rate != 0 && params.pre_roll_rate != native_rate {
            resample(&params.pre_roll, params.pre_roll_rate, native_rate)
        } else {
            params.pre_roll.clone()
        };
        buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(&pre);
        log::info!(
            "tinydict: recording: pre-pended {:.2} s of wake pre-roll",
            pre.len() as f64 / native_rate.max(1) as f64
        );
    }
    let limit_hit = Arc::new(AtomicBool::new(false));
    let err_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let max_raw_samples =
        (params.max_secs as usize).saturating_mul(native_rate as usize) * channels as usize;

    let cb_buffer = buffer.clone();
    let cb_limit = limit_hit.clone();
    let cb_stop = params.stop.clone();
    let cb_tap = params.tap.clone();
    let data_cb = move |data: &cpal::Data, _: &cpal::InputCallbackInfo| {
        let Some(mono) = convert_to_mono_f32(data, channels) else {
            return; // non-standard format — skip the buffer
        };
        // Tap for the wake-word stop monitor (best effort, never blocks).
        if let Some(buf) = &cb_tap {
            buf.push(native_rate, mono.clone());
        }
        let mut buf = cb_buffer.lock().unwrap_or_else(|e| e.into_inner());
        buf.extend_from_slice(&mono);
        if buf.len() >= max_raw_samples {
            cb_limit.store(true, Ordering::Relaxed);
            cb_stop.store(true, Ordering::Relaxed);
        }
    };

    let xruns = Arc::new(AtomicU32::new(0));
    let cb_err = err_seen.clone();
    let cb_stop = params.stop.clone();
    let cb_xruns = xruns.clone();
    let err_cb = move |e: cpal::Error| {
        // Xrun = the discontinuity flag on a WASAPI buffer: a glitch, not a
        // thread death — cpal keeps delivering buffers. We count them (logged
        // at the end) and do not abort the recording. Other errors are fatal.
        if matches!(e.kind(), cpal::ErrorKind::Xrun) {
            cb_xruns.fetch_add(1, Ordering::Relaxed);
            return;
        }
        *cb_err.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
        cb_stop.store(true, Ordering::Relaxed);
    };

    let stream = device
        .build_input_stream_raw(
            stream_config,
            format,
            data_cb,
            err_cb,
            Some(Duration::from_secs(5)),
        )
        .map_err(|e| format!("stream build: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("stream play: {e}"))?;

    // Wait for stop / limit / device error.
    loop {
        if params.stop.load(Ordering::Relaxed) || limit_hit.load(Ordering::Relaxed) {
            break;
        }
        if err_seen.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    drop(stream);

    let fatal = err_seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let reason = if fatal.is_some() {
        "error"
    } else if params.stop.load(Ordering::Relaxed) {
        "stop"
    } else if limit_hit.load(Ordering::Relaxed) {
        "limit"
    } else {
        "unknown"
    };
    if let Some(e) = &fatal {
        log::error!("tinydict: recording stream error: {e}");
    }
    let xrun_count = xruns.load(Ordering::Relaxed);
    if xrun_count > 0 {
        log::warn!(
            "tinydict: recording: {} discontinuity buffers (xrun) — glitches do not abort the recording",
            xrun_count
        );
    }

    let raw = std::mem::take(&mut *buffer.lock().unwrap_or_else(|e| e.into_inner()));
    log::info!(
        "tinydict: record: exit ({reason}), raw_samples={}",
        raw.len()
    );
    if raw.is_empty() {
        return Err(fatal.unwrap_or_else(|| "no audio captured".to_string()));
    }

    // Diagnostic dump of the raw capture (opt-in via TINYDICT_DUMP_AUDIO).
    dump_captured_audio(&raw, native_rate);

    let mono = downmix_to_mono(&raw, channels as usize);
    let samples = if native_rate != 16_000 {
        resample(&mono, native_rate, 16_000)
    } else {
        mono
    };
    // Fatal error + too little audio — return the cause, not
    // "too little" (otherwise the engine shows an unexplainable error).
    if let Some(e) = fatal {
        if samples.len() < 16_000 / 4 {
            return Err(format!(
                "{e} (captured {:.2} s)",
                samples.len() as f64 / 16_000.0
            ));
        }
        log::warn!(
            "tinydict: stream error, but captured {:.2} s — continuing",
            samples.len() as f64 / 16_000.0
        );
    }
    Ok((samples, native_rate))
}

pub(crate) fn pick_device(host: &cpal::Host, wanted: Option<&str>) -> Result<cpal::Device, String> {
    let wanted = wanted.filter(|s| *s != "default" && !s.trim().is_empty());
    if let Some(name) = wanted {
        if let Ok(devices) = host.input_devices() {
            for dev in devices {
                if device_name(&dev).as_str() == name {
                    return Ok(dev);
                }
            }
        }
        return Err(format!("microphone not found: {name}"));
    }
    host.default_input_device()
        .ok_or_else(|| "no default input device".to_string())
}

/// Converts a cpal::Data buffer to f32 mono (downmix + format conversion).
pub(crate) fn convert_to_mono_f32(data: &cpal::Data, channels: u16) -> Option<Vec<f32>> {
    let ch = channels.max(1) as usize;
    let frames = data.len() / ch;
    let mono: Vec<f32> = match data.sample_format() {
        SampleFormat::F32 => data.as_slice::<f32>()?[..frames * ch]
            .chunks(ch)
            .map(|f| f.iter().sum::<f32>() / ch as f32)
            .collect(),
        SampleFormat::F64 => data
            .as_slice::<f64>()?
            .iter()
            .map(|&v| v as f32)
            .collect(),
        SampleFormat::I8 => data
            .as_slice::<i8>()?
            .iter()
            .map(|&v| v as f32 / 128.0)
            .collect(),
        SampleFormat::I16 => data
            .as_slice::<i16>()?
            .iter()
            .map(|&v| v as f32 / 32768.0)
            .collect(),
        SampleFormat::I32 => data
            .as_slice::<i32>()?
            .iter()
            .map(|&v| v as f32 / 2147483648.0)
            .collect(),
        SampleFormat::I64 => data
            .as_slice::<i64>()?
            .iter()
            .map(|&v| v as f32 / 9.223372e18)
            .collect(),
        SampleFormat::U8 => data
            .as_slice::<u8>()?
            .iter()
            .map(|&v| (v as f32 - 128.0) / 128.0)
            .collect(),
        SampleFormat::U16 => data
            .as_slice::<u16>()?
            .iter()
            .map(|&v| (v as f32 - 32768.0) / 32768.0)
            .collect(),
        SampleFormat::U32 => data
            .as_slice::<u32>()?
            .iter()
            .map(|&v| (v as f32 - 2147483648.0) / 2147483648.0)
            .collect(),
        SampleFormat::U64 => data
            .as_slice::<u64>()?
            .iter()
            .map(|&v| (v as f32 - 9.223372e18) / 9.223372e18)
            .collect(),
        _ => return None, // I24/U24/DSD — not supported
    };
    // Downmix for non-f32 formats (there the mono row holds all channels).
    if ch > 1 && !matches!(data.sample_format(), SampleFormat::F32) {
        return Some(downmix_to_mono(&mono, ch));
    }
    Some(mono)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_mics_does_not_panic() {
        let _ = list_input_mics(); // the CI machine may have no devices
    }
}