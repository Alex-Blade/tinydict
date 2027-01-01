//! TinyDict CLI harness for development and smoke tests:
//!
//!   tinydict-harness list-mics                 — list microphones
//!   tinydict-harness record [SECS] [--out F] [--device N]
//!                                              — record from microphone → WAV
//!   tinydict-harness transcribe --file F [--lang auto|en|ru|uk]
//!                                              — transcribe WAV → text
//!   tinydict-harness type TEXT [--paste]       — inject text
//!   tinydict-harness engine [--config PATH]    — full engine (stdin commands)
//!   tinydict-harness wakeword [--phrase P] [--tts T | --file F]…
//!                                              — wake-word pipeline bench
//!                                                (synthetic/file audio → live
//!                                                Session → matcher; CPU/RTF)
//!   tinydict-harness wakeword-live [--phrase P] [--secs N]
//!                                              — real listener on the microphone
//!   tinydict-harness delete N [--combo C]     — delete N words (bench/manual)
//!   tinydict-harness wyoming [--bind HOST] [--port PORT]
//!                                              — Wyoming STT server (HA integration)
//!
//! On Linux/macOS without audio devices, record/transcribe work via --file.

use std::io::stdin;
use std::path::PathBuf;

use std::sync::Arc;

use tinydict_core::config::{Injection, Language};
use tinydict_core::{asr::AsrEngine, audio, bundle, engine, inject, wakeword, wav, wyoming};

fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        eprintln!("usage: tinydict-harness <list-mics|record|transcribe|type|engine|wakeword|wakeword-live|delete|wyoming> [args]");
        std::process::exit(2);
    };
    let rest = &args[1..];
    let res = match cmd.as_str() {
        "list-mics" => cmd_list_mics(),
        "record" => cmd_record(rest),
        "transcribe" => cmd_transcribe(rest),
        "type" => cmd_type(rest),
        "engine" => cmd_engine(rest),
        "wakeword" => cmd_wakeword(rest),
        "wakeword-live" => cmd_wakeword_live(rest),
        "delete" => cmd_delete(rest),
        "wyoming" => cmd_wyoming(rest),
        other => {
            eprintln!("unknown command: {other}");
            std::process::exit(2);
        }
    };
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn cmd_list_mics() -> Result<(), String> {
    let mics = audio::list_input_mics();
    if mics.is_empty() {
        println!("(no microphones found)");
        return Ok(());
    }
    for m in mics {
        println!("{}{}", m.name, if m.is_default { "  (default)" } else { "" });
    }
    Ok(())
}

fn cmd_record(args: &[String]) -> Result<(), String> {
    let mut secs: f32 = 3.0;
    let mut out = PathBuf::from("record.wav");
    let mut device: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                out = PathBuf::from(args.get(i + 1).ok_or("--out needs a value")?);
                i += 1;
            }
            "--device" => {
                device = Some(args.get(i + 1).ok_or("--device needs a value")?.clone());
                i += 1;
            }
            v => {
                secs = v.parse().map_err(|_| format!("bad secs: {v}"))?;
            }
        }
        i += 1;
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs_f32(secs));
        stop_clone.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    println!("recording {secs}s… (Ctrl+C to exit early)");
    let (samples, rate) = audio::record(audio::RecordParams {
        device: device.as_deref(),
        max_secs: 600,
        stop,
        tap: None,
        pre_roll: Vec::new(),
        pre_roll_rate: 0,
    })?;
    println!("captured {} samples @ {rate} Hz → resampled to 16k", samples.len());
    wav::write_wav(&out, &samples, 16_000)?;
    println!("written: {}", out.display());
    Ok(())
}

fn cmd_transcribe(args: &[String]) -> Result<(), String> {
    let mut file: Option<PathBuf> = None;
    let mut lang = Language::Auto;
    let mut models_dir = PathBuf::from("models");
    let mut work_dir = std::env::temp_dir().join("tinydict-harness");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--file" => {
                file = Some(PathBuf::from(args.get(i + 1).ok_or("--file needs a value")?));
                i += 1;
            }
            "--lang" => {
                lang = match args.get(i + 1).map(String::as_str).unwrap_or("") {
                    "en" => Language::En,
                    "ru" => Language::Ru,
                    "uk" => Language::Uk,
                    "auto" => Language::Auto,
                    v => return Err(format!("bad lang: {v}")),
                };
                i += 1;
            }
            "--models" => {
                models_dir = PathBuf::from(args.get(i + 1).ok_or("--models needs a value")?);
                i += 1;
            }
            "--work" => {
                work_dir = PathBuf::from(args.get(i + 1).ok_or("--work needs a value")?);
                i += 1;
            }
            v => return Err(format!("unknown arg: {v}")),
        }
        i += 1;
    }
    let file = file.ok_or("--file is required")?;
    let audio_data = wav::read_wav(&file)?;
    println!(
        "wav: {} samples @ {} Hz",
        audio_data.samples.len(),
        audio_data.sample_rate
    );
    // Resample to 16 kHz if needed.
    let stats = |v: &[f32]| {
        if v.is_empty() {
            return (0.0f64, 0.0f32);
        }
        let rms = (v.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>() / v.len() as f64).sqrt();
        let peak = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        (rms, peak)
    };
    let (rms_in, peak_in) = stats(&audio_data.samples);
    println!("input: rms={rms_in:.4} peak={peak_in:.4}");
    let samples = if audio_data.sample_rate != 16_000 {
        tinydict_core::resample::resample(&audio_data.samples, audio_data.sample_rate, 16_000)
    } else {
        audio_data.samples.clone()
    };
    let (rms_out, peak_out) = stats(&samples);
    println!("resampled 16k: {} samples, rms={rms_out:.4} peak={peak_out:.4}", samples.len());

    let paths = bundle::ensure_models(&models_dir, &work_dir)?;
    println!("models unpacked to {}", work_dir.join("models").display());
    let engine = AsrEngine::load(&paths, AsrEngine::recommended_threads())?;
    println!("langs: {:?}", engine.languages());

    let detected = engine.detect_language(&samples);
    println!("lid detected: {detected:?}");
    if std::env::var("TINYDEBUG_LID").is_ok() {
        println!("lid debug: {}", engine.lid_debug(&samples));
    }
    let lang_code = match lang.code() {
        Some(c) => c,
        None => detected.unwrap_or("ru"),
    };
    let t = std::time::Instant::now();
    let text = engine.transcribe(&samples, lang_code);
    println!("transcribe ({lang_code}, {:?}):", t.elapsed());
    println!("{text}");
    if std::env::var("TINYDEBUG_WORDS").is_ok() {
        let words = engine.transcribe_words(&samples, lang_code);
        println!("raw words ({}):", words.len());
        for w in words.iter().take(50) {
            println!("  {:?} [{}..{}]", w.text, w.start, w.end);
        }
    }
    Ok(())
}

/// Wyoming STT server for Home Assistant: passive, no microphone / dictation.
/// Models load once; decoding is serialized inside `TinyAsrTranscriber`.
fn cmd_wyoming(args: &[String]) -> Result<(), String> {
    let mut bind_host = "0.0.0.0".to_string();
    let mut port: u16 = 10300;
    let mut models_dir = PathBuf::from("models");
    let mut work_dir = std::env::temp_dir().join("tinydict-wyoming");
    let mut default_lang = "ru".to_string();
    let mut threads: Option<usize> = None;
    let mut max_utterance_secs: u64 = 60;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" => {
                bind_host = args.get(i + 1).ok_or("--bind needs a value")?.clone();
                i += 1;
            }
            "--port" => {
                port = args
                    .get(i + 1)
                    .ok_or("--port needs a value")?
                    .parse()
                    .map_err(|_| "--port must be a number")?;
                i += 1;
            }
            "--models" => {
                models_dir = PathBuf::from(args.get(i + 1).ok_or("--models needs a value")?);
                i += 1;
            }
            "--app-data" | "--work" => {
                work_dir = PathBuf::from(args.get(i + 1).ok_or("--app-data needs a value")?);
                i += 1;
            }
            "--default-lang" => {
                let v = args.get(i + 1).ok_or("--default-lang needs a value")?.clone();
                if !matches!(v.as_str(), "en" | "ru" | "uk") {
                    return Err(format!("bad default-lang: {v} (en|ru|uk)"));
                }
                default_lang = v;
                i += 1;
            }
            "--threads" => {
                threads = Some(
                    args.get(i + 1)
                        .ok_or("--threads needs a value")?
                        .parse()
                        .map_err(|_| "--threads must be a number")?,
                );
                i += 1;
            }
            "--max-utterance-secs" => {
                max_utterance_secs = args
                    .get(i + 1)
                    .ok_or("--max-utterance-secs needs a value")?
                    .parse()
                    .map_err(|_| "--max-utterance-secs must be a number")?;
                i += 1;
            }
            v => return Err(format!("unknown arg: {v}")),
        }
        i += 1;
    }
    let bind: std::net::SocketAddr = if bind_host.contains(':') {
        bind_host.parse().map_err(|_| format!("bad --bind: {bind_host}"))?
    } else {
        format!("{bind_host}:{port}")
            .parse()
            .map_err(|_| format!("bad --bind/--port: {bind_host}:{port}"))?
    };
    let paths = bundle::ensure_models(&models_dir, &work_dir)?;
    println!("models unpacked to {}", work_dir.join("models").display());
    let engine = AsrEngine::load(&paths, threads.unwrap_or_else(AsrEngine::recommended_threads))?;
    println!("langs: {:?}", engine.languages());
    let config = wyoming::ServerConfig {
        bind,
        default_lang,
        max_utterance_secs,
    };
    wyoming::serve(
        Arc::new(wyoming::TinyAsrTranscriber::new(engine)),
        config,
    )
}

fn cmd_type(args: &[String]) -> Result<(), String> {
    let mut paste = false;
    let mut text_parts: Vec<&str> = Vec::new();
    for a in args {
        if a == "--paste" {
            paste = true;
        } else {
            text_parts.push(a);
        }
    }
    let text = text_parts.join(" ");
    if text.is_empty() {
        return Err("usage: type TEXT [--paste]".to_string());
    }
    let method = if paste { Injection::Paste } else { Injection::Type };
    inject::inject(&text, method)?;
    println!("injected via {:?}", method);
    Ok(())
}

fn cmd_delete(args: &[String]) -> Result<(), String> {
    let mut count: Option<usize> = None;
    let mut combo_str = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--combo" => {
                combo_str = args.get(i + 1).cloned().ok_or("--combo needs a value")?;
                i += 1;
            }
            v => {
                count = Some(v.parse().map_err(|_| format!("bad count: {v}"))?);
            }
        }
        i += 1;
    }
    let count = count.ok_or("usage: delete N [--combo C]")?;
    let combo = if combo_str.trim().is_empty() {
        tinydict_core::config::DeleteWordsConfig::default()
            .combo()
            .map_err(|e| format!("platform default combo: {e}"))?
    } else {
        tinydict_core::config::parse_combo(&combo_str)
            .ok_or_else(|| format!("cannot parse combo: {combo_str}"))?
    };
    let t0 = std::time::Instant::now();
    inject::delete_words(count, &combo)?;
    println!(
        "deleted {count} word(s) via {combo_str:?} in {:.3} s ({:.3} s/word)",
        t0.elapsed().as_secs_f64(),
        if count > 0 { t0.elapsed().as_secs_f64() / count as f64 } else { 0.0 }
    );
    Ok(())
}

/// Resident set size in KiB (Linux /proc/self/status); None elsewhere.
fn rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next()?.parse().ok();
            }
        }
    }
    None
}

fn cmd_engine(args: &[String]) -> Result<(), String> {
    let mut config_path = std::env::temp_dir().join("tinydict-harness-config.json");
    let mut models_dir = PathBuf::from("models");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                config_path = PathBuf::from(args.get(i + 1).ok_or("--config needs a value")?);
                i += 1;
            }
            "--models" => {
                models_dir = PathBuf::from(args.get(i + 1).ok_or("--models needs a value")?);
                i += 1;
            }
            v => return Err(format!("unknown arg: {v}")),
        }
        i += 1;
    }
    let work_dir = std::env::temp_dir().join("tinydict-harness-engine");
    let (status_tx, status_rx) = std::sync::mpsc::channel();
    let eng = engine::spawn(
        engine::EngineOpts {
            config_path: config_path.clone(),
            resource_dir: models_dir,
            app_data_dir: work_dir.clone(),
            inject: None,
            delete_words: None,
        },
        status_tx,
    );
    println!("engine running (config: {})", config_path.display());
    println!("stdin: <Enter> = toggle, s = stop, c = cancel, r = reload, l = listen, q = quit");

    // Print statuses in a separate thread.
    std::thread::spawn(move || {
        while let Ok(st) = status_rx.recv() {
            println!("[state] {:?}{}", st.state, match &st.last_error {
                Some(e) => format!(" error={e}"),
                None => String::new(),
            });
            if let Some(t) = &st.last_transcript {
                println!("[transcript] {t}");
            }
        }
    });

    let input = stdin();
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line).unwrap_or(0) == 0 {
            break; // EOF
        }
        match line.trim() {
            "" => eng.toggle(),
            "s" => eng.stop(),
            "c" => eng.cancel(),
            "r" => eng.reload_config(),
            "l" => eng.toggle_listening(),
            "q" => break,
            other => println!("unknown command: {other}"),
        }
    }
    eng.quit();
    println!("bye");
    Ok(())
}

// ---------------------------------------------------------------------------
// wakeword bench: synthetic/file audio → live Session → matcher
// ---------------------------------------------------------------------------

/// Process CPU time in seconds (utime+stime). Linux: /proc/self/stat;
/// elsewhere: wall time as a fallback (the bench is a dev tool).
fn cpu_secs() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
            // Field 14 = utime, 15 = stime (1-based, after the comm field).
            let fields: Vec<&str> = stat.split(' ').collect();
            // comm may contain spaces/parens — find the last ')' first.
            if let Some(close) = stat.rfind(')') {
                let rest: Vec<&str> = stat[close + 1..].split(' ').collect();
                // rest[0] = state (field 3), so utime = rest[11], stime = rest[12].
                if let (Ok(u), Ok(s)) = (
                    rest.get(11).unwrap_or(&"0").parse::<f64>(),
                    rest.get(12).unwrap_or(&"0").parse::<f64>(),
                ) {
                    let ticks = u + s;
                    return ticks / 100.0; // USER_HZ = 100
                }
            }
            let _ = fields;
        }
    }
    0.0
}

/// Synthesize text to 16 kHz mono f32 via the system espeak-ng CLI.
fn tts_16k(text: &str, lang: &str) -> Result<Vec<f32>, String> {
    let dir = std::env::temp_dir().join("tinydict-harness-tts");
    std::fs::create_dir_all(&dir).map_err(|e| format!("tts dir: {e}"))?;
    let wav_path = dir.join(format!("tts-{}.wav", std::process::id()));
    let status = std::process::Command::new("espeak-ng")
        .args(["-v", lang, "-s", "150", "-w"])
        .arg(&wav_path)
        .arg(text)
        .status()
        .map_err(|e| {
            format!("espeak-ng CLI not available ({e}) — use --file with a WAV instead")
        })?;
    if !status.success() {
        return Err(format!("espeak-ng exited with {status}"));
    }
    let audio = wav::read_wav(&wav_path)?;
    let samples = if audio.sample_rate != 16_000 {
        tinydict_core::resample::resample(&audio.samples, audio.sample_rate, 16_000)
    } else {
        audio.samples
    };
    Ok(samples)
}

fn cmd_wakeword(args: &[String]) -> Result<(), String> {
    let mut phrase = String::new();
    let mut stop = String::new();
    let mut tts: Vec<(String, String)> = Vec::new(); // (text, lang)
    let mut files: Vec<PathBuf> = Vec::new();
    let mut lang = "en";
    let mut models_dir = PathBuf::from("models");
    let mut work_dir = std::env::temp_dir().join("tinydict-harness-wakeword");
    let mut espeak_dir: Option<PathBuf> = None;
    let mut phonetic = true;
    let mut fast = false; // feed faster than real time (default: real-time pace)
    let mut all_langs = false; // session over all model languages (default: by phrase script)
    let mut session_lang_override: Option<String> = None;
    let mut delete_template: Option<String> = None;
    let mut delete_max: usize = 20;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--phrase" => {
                phrase = args.get(i + 1).cloned().ok_or("--phrase needs a value")?;
                i += 1;
            }
            "--stop" => {
                stop = args.get(i + 1).cloned().ok_or("--stop needs a value")?;
                i += 1;
            }
            "--tts" => {
                let text = args.get(i + 1).cloned().ok_or("--tts needs a value")?;
                tts.push((text, lang.to_string()));
                i += 1;
            }
            "--tts-ru" => {
                let text = args.get(i + 1).cloned().ok_or("--tts-ru needs a value")?;
                tts.push((text, "ru".to_string()));
                i += 1;
            }
            "--file" => {
                files.push(PathBuf::from(
                    args.get(i + 1).ok_or("--file needs a value")?,
                ));
                i += 1;
            }
            "--lang" => {
                lang = args.get(i + 1).ok_or("--lang needs a value")?;
                i += 1;
            }
            "--models" => {
                models_dir = PathBuf::from(args.get(i + 1).ok_or("--models needs a value")?);
                i += 1;
            }
            "--work" => {
                work_dir = PathBuf::from(args.get(i + 1).ok_or("--work needs a value")?);
                i += 1;
            }
            "--espeak" => {
                espeak_dir = Some(PathBuf::from(
                    args.get(i + 1).ok_or("--espeak needs a value")?,
                ));
                i += 1;
            }
            "--no-phonetic" => {
                phonetic = false;
                i += 1;
            }
            "--fast" => {
                fast = true;
                i += 1;
            }
            "--all-langs" => {
                all_langs = true;
                i += 1;
            }
            "--session-lang" => {
                session_lang_override = Some(
                    args.get(i + 1).ok_or("--session-lang needs a value")?
                        .clone(),
                );
                i += 1;
            }
            "--delete-template" => {
                delete_template = Some(
                    args.get(i + 1).cloned().ok_or("--delete-template needs a value")?,
                );
                i += 1;
            }
            "--delete-max" => {
                delete_max = args
                    .get(i + 1)
                    .and_then(|v| v.parse().ok())
                    .ok_or("--delete-max needs a number")?;
                i += 1;
            }
            v => return Err(format!("unknown arg: {v}")),
        }
        i += 1;
    }
    if phrase.trim().is_empty() {
        return Err("--phrase is required".into());
    }

    // --- Test audio timeline: silence → segments → silence -----------------
    let silence = |secs: f32| vec![0.0f32; (16_000.0 * secs) as usize];
    let mut timeline: Vec<f32> = Vec::new();
    let mut segment_ends: Vec<f64> = Vec::new(); // audio-time of each segment end
    timeline.extend(silence(0.5));
    for (text, tlang) in &tts {
        let seg = tts_16k(text, tlang)?;
        println!("[tts {tlang}] {text:?} → {} samples", seg.len());
        timeline.extend(seg.clone());
        segment_ends.push(timeline.len() as f64 / 16_000.0);
        timeline.extend(silence(0.7));
    }
    for f in &files {
        let a = wav::read_wav(f)?;
        let seg = if a.sample_rate != 16_000 {
            tinydict_core::resample::resample(&a.samples, a.sample_rate, 16_000)
        } else {
            a.samples
        };
        println!("[file] {} → {} samples", f.display(), seg.len());
        timeline.extend(seg.clone());
        segment_ends.push(timeline.len() as f64 / 16_000.0);
        timeline.extend(silence(0.7));
    }
    timeline.extend(silence(0.5));
    let audio_secs = timeline.len() as f64 / 16_000.0;
    println!(
        "timeline: {:.2} s of audio ({} segments)",
        audio_secs,
        segment_ends.len()
    );

    // --- Models + session ---------------------------------------------------
    let paths = bundle::ensure_models(&models_dir, &work_dir)?;
    let asr = AsrEngine::load(&paths, AsrEngine::recommended_threads())?;
    let langs: Vec<String> = asr.languages();
    println!("langs: {langs:?}");

    let cpu0 = cpu_secs();
    let rss0 = rss_kib();
    // Session languages: estimated from the phrase's script, exactly like the
    // engine's listener (multi-language sessions mis-pick on short utterances
    // and cost an extra full-context pass per language).
    let session_langs: Vec<String> = if let Some(l) = session_lang_override {
        vec![l]
    } else if all_langs {
        langs.clone()
    } else if let Some(t) = &delete_template {
        // Union of wake-phrase and delete-template scripts (like the engine's
        // listening_langs): the cost of cross-script templates is the
        // load-test scenario C.
        let mut union = wakeword::estimate_langs(&phrase, &langs);
        for l in wakeword::estimate_langs(&t.replace("{n}", " "), &langs) {
            if !union.iter().any(|x| *x == l) {
                union.push(l);
            }
        }
        union
    } else {
        wakeword::estimate_langs(&phrase, &langs)
    };
    println!(
        "session langs: {:?}{}",
        session_langs,
        if all_langs { " (all, --all-langs)" } else { " (by phrase script)" }
    );
    let lang_refs: Vec<&str> = session_langs.iter().map(String::as_str).collect();
    let mut session =
        tinyasr::Session::new(asr.models(), &lang_refs, tinyasr_options_for_bench(&session_langs));

    // --- Feed in 250 ms chunks (like the real listener) ---------------------
    let mut matcher = {
        let dir = match espeak_dir.clone() {
            Some(d) => d,
            None => bundle::ensure_espeak_data(&models_dir, &work_dir)
                .unwrap_or_else(|_| std::env::temp_dir()),
        };
        wakeword::WakeMatcher::new(wakeword::MatchKind::Wake, &phrase, phonetic, &dir)
            .map_err(|e| format!("matcher: {e}"))?
    };
    let mut delete_matcher = match &delete_template {
        Some(t) => match wakeword::DeleteWordsMatcher::new(t, delete_max) {
            Ok(m) => Some(m),
            Err(e) => {
                eprintln!("delete matcher disabled: {e}");
                None
            }
        },
        None => None,
    };
    let mut stop_matcher = if stop.trim().is_empty() {
        None
    } else {
        let dir = espeak_dir.clone().unwrap_or_else(|| std::env::temp_dir().to_path_buf());
        wakeword::WakeMatcher::new(wakeword::MatchKind::Stop, &stop, phonetic, &dir).ok()
    };

    let chunk = 4000; // 250 ms @ 16 kHz
    let chunk_secs = 0.25;
    let mut hits: Vec<(f64, &'static str)> = Vec::new();
    // First detection per kind only: a live `Partial` match is followed by the
    // end-of-turn `Commit` of the same utterance, which would otherwise report
    // the phrase a second time. Production stops the listener on the first hit.
    let mut wake_detected = false;
    let mut stop_detected = false;
    let mut last_commit_words: Vec<String> = Vec::new();
    let feed_start = std::time::Instant::now();
    let mut decode_wall = 0.0f64;
    for (ci, chunk_audio) in timeline.chunks(chunk).enumerate() {
        if !fast {
            // Real-time pace (like the mic): wait until this chunk's position.
            let target =
                feed_start + std::time::Duration::from_secs_f64(ci as f64 * chunk_secs);
            let now = std::time::Instant::now();
            if target > now {
                std::thread::sleep(target - now);
            }
        }
        let t0 = std::time::Instant::now();
        for ev in session.push(chunk_audio) {
            match ev {
                tinyasr::Event::Commit(words) => {
                    let texts: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
                    println!(
                        "[commit @{:.2}s #{}] {:?}",
                        (ci as f64 + 1.0) * chunk_secs,
                        ci,
                        texts
                    );
                    // Delete first (Commit only), like the production
                    // listener: a delete command must not start a recording.
                    if let Some(dm) = delete_matcher.as_mut() {
                        if let Some(n) = dm.feed(&words) {
                            println!("[DELETE n={n}]");
                            hits.push(((ci as f64 + 1.0) * chunk_secs, "DELETE"));
                            dm.reset();
                            matcher.reset();
                        }
                    }
                    if !wake_detected && matcher.feed(&words) {
                        hits.push(((ci as f64 + 1.0) * chunk_secs, "WAKE"));
                        wake_detected = true;
                        matcher.reset();
                    }
                    if !stop_detected {
                        if let Some(sm) = stop_matcher.as_mut() {
                            if sm.feed(&words) {
                                hits.push(((ci as f64 + 1.0) * chunk_secs, "STOP"));
                                stop_detected = true;
                                sm.reset();
                            }
                        }
                    }
                    last_commit_words = texts;
                }
                tinyasr::Event::Eou { at, p } => {
                    println!("[eou @{at:.2}s p={p:.2}]");
                }
                tinyasr::Event::Language(l) => {
                    println!("[language → {l}]");
                }
                tinyasr::Event::Partial { open, tail } => {
                    if std::env::var("TINYDEBUG_EVENTS").is_ok() {
                        let ow: Vec<&str> = open.iter().map(|w| w.text.as_str()).collect();
                        let tw: Vec<&str> = tail.iter().map(|w| w.text.as_str()).collect();
                        println!("[partial open={ow:?} tail={tw:?}]");
                    }
                    // Live hypothesis — immediate detection, exactly like the
                    // production listener / stop monitor (not only at Commit).
                    if !wake_detected && matcher.feed_hypothesis(&open, &tail) {
                        hits.push(((ci as f64 + 1.0) * chunk_secs, "WAKE"));
                        wake_detected = true;
                        matcher.reset();
                    }
                    if !stop_detected {
                        if let Some(sm) = stop_matcher.as_mut() {
                            if sm.feed_hypothesis(&open, &tail) {
                                hits.push(((ci as f64 + 1.0) * chunk_secs, "STOP"));
                                stop_detected = true;
                                sm.reset();
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        decode_wall += t0.elapsed().as_secs_f64();
    }
    let wall = feed_start.elapsed().as_secs_f64();
    let cpu = cpu_secs() - cpu0;
    drop(session);

    println!("\n=== bench summary ===");
    println!("audio:        {audio_secs:.2} s");
    println!(
        "mode:         {}",
        if fast { "fast (no pacing)" } else { "real-time pace" }
    );
    println!("wall time:    {wall:.2} s");
    println!(
        "decode wall:  {decode_wall:.2} s  ({:.2}× of audio)",
        decode_wall / audio_secs
    );
    println!("cpu time:     {cpu:.2} s  ({:.2} cpu-s per audio-s)", cpu / audio_secs);
    if let (Some(a), Some(b)) = (rss0, rss_kib()) {
        println!("rss:          {a} KiB → {b} KiB (Δ {} KiB)", b as i64 - a as i64);
    }
    println!("commits:      {} (last: {:?})", last_commit_words.len(), last_commit_words);
    if hits.is_empty() {
        println!("matches:      NONE — phrase was not detected");
    } else {
        for (t, kind) in &hits {
            println!("match:        {kind} at ~{t:.2} s");
        }
    }
    // Segment-end vs hit proximity (detection latency estimate).
    for (t, kind) in &hits {
        if let Some(&end) = segment_ends.iter().find(|e| (t - *e).abs() < 2.0) {
            println!("latency:      {kind} detected {:.2} s after segment end", t - end);
        }
    }
    Ok(())
}

fn tinyasr_options_for_bench(langs: &[String]) -> tinyasr::Options {
    let start = std::time::Instant::now();
    let mut opt = tinyasr::Options::default();
    opt.start_lang = langs.first().cloned().unwrap_or_default();
    opt.beam = 1;
    opt.low_cpu = true;
    opt.clock = Some(Box::new(move || start.elapsed().as_secs_f64()));
    opt
}

// ---------------------------------------------------------------------------
// wakeword-live: the real listener on the real microphone
// ---------------------------------------------------------------------------

fn cmd_wakeword_live(args: &[String]) -> Result<(), String> {
    let mut phrase = "hey dict".to_string();
    let mut device: Option<String> = None;
    let mut models_dir = PathBuf::from("models");
    let mut work_dir = std::env::temp_dir().join("tinydict-harness-wakeword-live");
    let mut espeak_dir: Option<PathBuf> = None;
    let mut phonetic = true;
    let mut secs: f64 = 0.0; // 0 → run until wake / Ctrl+C
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--phrase" => {
                phrase = args.get(i + 1).cloned().ok_or("--phrase needs a value")?;
                i += 1;
            }
            "--device" => {
                device = Some(args.get(i + 1).cloned().ok_or("--device needs a value")?);
                i += 1;
            }
            "--models" => {
                models_dir = PathBuf::from(args.get(i + 1).ok_or("--models needs a value")?);
                i += 1;
            }
            "--work" => {
                work_dir = PathBuf::from(args.get(i + 1).ok_or("--work needs a value")?);
                i += 1;
            }
            "--espeak" => {
                espeak_dir = Some(PathBuf::from(
                    args.get(i + 1).ok_or("--espeak needs a value")?,
                ));
                i += 1;
            }
            "--no-phonetic" => {
                phonetic = false;
                i += 1;
            }
            "--secs" => {
                secs = args
                    .get(i + 1)
                    .and_then(|v| v.parse().ok())
                    .ok_or("--secs needs a number")?;
                i += 1;
            }
            v => return Err(format!("unknown arg: {v}")),
        }
        i += 1;
    }

    let paths = bundle::ensure_models(&models_dir, &work_dir)?;
    let asr = std::sync::Arc::new(AsrEngine::load(&paths, AsrEngine::recommended_threads())?);
    let langs: Vec<String> = asr.languages();

    let dir = match espeak_dir {
        Some(d) => d,
        None => bundle::ensure_espeak_data(&models_dir, &work_dir).unwrap_or_default(),
    };

    let woke = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let woke2 = std::sync::Arc::clone(&woke);
    let listener = wakeword::Listener::spawn(
        std::sync::Arc::clone(&asr),
        wakeword::ListenerOpts {
            device,
            langs,
            phrase: phrase.clone(),
            phonetic: phonetic && dir.as_path() != std::path::Path::new(""),
            espeak_data_dir: dir,
            delete_template: None,
            delete_max_words: 20,
        },
        move |ev| match ev {
            wakeword::ListenerEvent::Wake { .. } => {
                println!("[wake] phrase detected!");
                woke2.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            wakeword::ListenerEvent::DeleteWords { count } => {
                println!("[delete-words] n={count}");
            }
            wakeword::ListenerEvent::Failed(e) => {
                eprintln!("[listener failed] {e}");
            }
        },
    );

    println!("listening for {phrase:?} (Ctrl+C or wake to exit)…");
    let start = std::time::Instant::now();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if woke.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        if secs > 0.0 && start.elapsed().as_secs_f64() >= secs {
            println!("[timeout] {secs} s elapsed, no wake");
            break;
        }
    }
    drop(listener); // stops + joins
    println!("listener stopped after {:.1} s", start.elapsed().as_secs_f64());
    Ok(())
}