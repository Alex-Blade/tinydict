//! Generates `models/espeak-data.tgz` — the espeak-ng data subset for the
//! wake-word phonetic matching layer (phoneme tables + en/ru/uk dictionaries
//! and language definitions).
//!
//! The data is extracted from the espeak-ng crate's own bundled copy (the
//! exact layout the crate expects), filtered to the subset TinyDict needs,
//! and packed as tar.gz. Run via `scripts/fetch-espeak-data.sh`.

use std::fs;
use std::path::Path;

/// Files copied as-is (top level).
const ROOT_FILES: &[&str] = &[
    "phondata",
    "phondata-manifest",
    "phonindex",
    "phontab",
    "intonations",
];

/// Language-group directories copied as-is (gmw → en; zle → ru, uk).
const LANG_DIRS: &[&str] = &["gmw", "zle"];

/// Dictionary files copied as-is.
const DICTS: &[&str] = &["en_dict", "ru_dict", "uk_dict"];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = Path::new("models/espeak-data.tgz").to_path_buf();
    let mut work = std::env::temp_dir().join("tinydict-espeak-gen");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                out = args[i + 1].clone().into();
                i += 1;
            }
            "--work" => {
                work = args[i + 1].clone().into();
                i += 1;
            }
            v => {
                eprintln!("unknown arg: {v}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    // 1. Extract the full bundled data (crate-expected layout).
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).expect("create work dir");
    espeak_ng::install_bundled_data(&work).expect("install bundled espeak data");
    println!("extracted bundled data to {}", work.display());

    // 2. Filter to the subset.
    let subset = work.join("subset");
    fs::create_dir_all(&subset).expect("create subset dir");
    let mut copied = 0usize;
    for name in ROOT_FILES.iter().chain(DICTS.iter()) {
        let src = work.join(name);
        if !src.exists() {
            eprintln!("WARNING: {name} missing from bundled data");
            continue;
        }
        fs::copy(&src, subset.join(name)).expect("copy file");
        copied += 1;
    }
    for lang_dir in LANG_DIRS {
        let src = work.join("lang").join(lang_dir);
        if !src.exists() {
            eprintln!("WARNING: lang/{lang_dir} missing from bundled data");
            continue;
        }
        let dest = subset.join("lang").join(lang_dir);
        fs::create_dir_all(&dest).expect("create lang dir");
        for entry in fs::read_dir(&src).expect("read lang dir") {
            let entry = entry.expect("dir entry");
            fs::copy(entry.path(), dest.join(entry.file_name())).expect("copy lang file");
            copied += 1;
        }
    }
    println!("subset: {copied} files");

    // 3. Sanity check: the subset must produce IPA for en/ru/uk.
    for (lang, text) in [("en", "hey dict"), ("ru", "дикт"), ("uk", "дикт")] {
        match espeak_ng::EspeakNg::with_data_dir(lang, &subset) {
            Ok(engine) => match engine.text_to_phonemes(text) {
                Ok(ipa) => println!("check {lang}: {text:?} → {ipa:?}"),
                Err(e) => {
                    eprintln!("FAIL: {lang} phonemes: {e}");
                    std::process::exit(1);
                }
            },
            Err(e) => {
                eprintln!("FAIL: {lang} engine: {e}");
                std::process::exit(1);
            }
        }
    }

    // 4. Pack as tar.gz.
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).expect("create out dir");
    }
    let f = fs::File::create(&out).expect("create out file");
    let gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.append_dir_all(".", &subset).expect("append to tar");
    tar.finish().expect("finish tar");
    let size = fs::metadata(&out).expect("out size").len();
    println!("written {} ({:.1} MiB)", out.display(), size as f64 / (1024.0 * 1024.0));
}