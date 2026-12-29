//! TinyDict CLI harness for development and smoke tests:
//!
//!   tinydict-harness list-mics                 — list microphones
//!   tinydict-harness record [SECS] [--out F] [--device N]
//!                                              — record from microphone → WAV
//!   tinydict-harness transcribe --file F [--lang auto|en|ru|uk]
//!                                              — transcribe WAV → text
//!   tinydict-harness type TEXT [--paste]       — inject text
//!   tinydict-harness engine [--config PATH]    — full engine (stdin commands)
//!
//! On Linux/macOS without audio devices, record/transcribe work via --file.

use std::io::stdin;
use std::path::PathBuf;

use tinydict_core::config::{Injection, Language};
use tinydict_core::{asr::AsrEngine, audio, bundle, engine, inject, wav};

fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        eprintln!("usage: tinydict-harness <list-mics|record|transcribe|type|engine> [args]");
        std::process::exit(2);
    };
    let rest = &args[1..];
    let res = match cmd.as_str() {
        "list-mics" => cmd_list_mics(),
        "record" => cmd_record(rest),
        "transcribe" => cmd_transcribe(rest),
        "type" => cmd_type(rest),
        "engine" => cmd_engine(rest),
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
        },
        status_tx,
    );
    println!("engine running (config: {})", config_path.display());
    println!("stdin: <Enter> = toggle, s = stop, c = cancel, r = reload, q = quit");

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
            "q" => break,
            other => println!("unknown command: {other}"),
        }
    }
    eng.quit();
    println!("bye");
    Ok(())
}