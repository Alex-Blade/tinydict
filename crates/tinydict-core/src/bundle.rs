//! Model bundle: gzip files from resources are unpacked into the app-data dir
//! on first run. Integrity — CRC32 inside gzip (flate2 checks it on
//! decompression) + re-check of existing files by marker.

use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;

/// Model file names: (gz in resources, unpacked into app-data).
const MODELS: [(&str, &str); 4] = [
    ("en-ru-uk.tzf.gz", "en-ru-uk.tzf"),
    ("silero_vad.onnx.gz", "silero_vad.onnx"),
    ("tinylid.bin.gz", "tinylid.bin"),
    ("tinypar.tpar.gz", "tinypar.tpar"),
];

/// espeak-ng data subset (phoneme tables + en/ru/uk dicts and lang files) for
/// the wake-word phonetic matching layer. Unpacked as a tar.gz into
/// `app_data/models/espeak-data/`. Optional: without it, phonetic matching is
/// off (text matching still works).
const ESPEAK_DATA: &str = "espeak-data.tgz";
/// Marker file inside the unpacked espeak data.
const ESPEAK_MARKER: &str = "phondata";

/// Raw bytes of an embedded resource (the `models/*.gz` files + espeak data).
///
/// With the `embedded-models` feature the release binary carries the whole
/// model bundle, so the app is a single self-contained file and needs nothing
/// beside it. Without the feature (dev builds) this returns `None` and the
/// callers fall back to reading the resource from `resource_dir`.
///
/// Note: `include_bytes!` requires the files to exist at compile time, which is
/// why the feature is off by default (models are gitignored / fetched on demand).
#[cfg(feature = "embedded-models")]
fn embedded_resource(name: &str) -> Option<&'static [u8]> {
    let bytes: &[u8] = match name {
        "en-ru-uk.tzf.gz" => include_bytes!("../../../models/en-ru-uk.tzf.gz"),
        "silero_vad.onnx.gz" => include_bytes!("../../../models/silero_vad.onnx.gz"),
        "tinylid.bin.gz" => include_bytes!("../../../models/tinylid.bin.gz"),
        "tinypar.tpar.gz" => include_bytes!("../../../models/tinypar.tpar.gz"),
        "espeak-data.tgz" => include_bytes!("../../../models/espeak-data.tgz"),
        _ => return None,
    };
    Some(bytes)
}

#[cfg(not(feature = "embedded-models"))]
fn embedded_resource(_name: &str) -> Option<&'static [u8]> {
    None
}

/// Paths of the unpacked models in the app-data dir.
pub struct ModelPaths {
    pub asr: PathBuf,
    pub vad: PathBuf,
    pub lid: PathBuf,
    pub para: PathBuf,
}

impl ModelPaths {
    fn from_dir(dir: &Path) -> Self {
        Self {
            asr: dir.join("en-ru-uk.tzf"),
            vad: dir.join("silero_vad.onnx"),
            lid: dir.join("tinylid.bin"),
            para: dir.join("tinypar.tpar"),
        }
    }

    pub fn all(&self) -> Vec<&Path> {
        vec![&self.asr, &self.vad, &self.lid, &self.para]
    }
}

/// Ensures that the models are unpacked into `app_data/models` from `resource_dir`.
///
/// If all files are already in place and valid — does nothing (fast path).
/// Otherwise unpacks the missing/corrupt ones. Returns `Err` with a description
/// if the resource is not found or the gzip is corrupt.
pub fn ensure_models(resource_dir: &Path, app_data: &Path) -> Result<ModelPaths, String> {
    let out_dir = app_data.join("models");
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("models dir: {e}"))?;
    let paths = ModelPaths::from_dir(&out_dir);

    // Fast path: everything is in place and nonzero.
    if paths.all().iter().all(|p| p.exists() && std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
    {
        return Ok(paths);
    }

    for (gz_name, out_name) in MODELS {
        let out_path = out_dir.join(out_name);
        if out_path.exists() && std::fs::metadata(&out_path).map(|m| m.len() > 0).unwrap_or(false) {
            continue;
        }
        // Embedded bytes win (self-contained release binary); otherwise read the
        // resource from disk (dev builds / externally bundled resources).
        let gz_bytes = match embedded_resource(gz_name) {
            Some(b) => std::borrow::Cow::Borrowed(b),
            None => std::borrow::Cow::Owned(
                std::fs::read(resource_dir.join(gz_name))
                    .map_err(|e| format!("model resource {gz_name}: {e}"))?,
            ),
        };
        let mut decoder = GzDecoder::new(gz_bytes.as_ref());
        let mut buf = Vec::new();
        decoder
            .read_to_end(&mut buf)
            .map_err(|e| format!("gunzip {gz_name} (corrupt archive?): {e}"))?;
        if buf.is_empty() {
            return Err(format!("model {gz_name} unpacked to an empty file"));
        }
        // Atomic write: tmp → rename.
        let tmp = out_path.with_extension("tmp");
        std::fs::write(&tmp, &buf).map_err(|e| format!("write {out_name}: {e}"))?;
        std::fs::rename(&tmp, &out_path).map_err(|e| format!("rename {out_name}: {e}"))?;
        log::info!("tinydict: model {out_name} unpacked ({} bytes)", buf.len());
    }
    Ok(paths)
}

/// Ensures the espeak-ng data subset is unpacked into `app_data/models/espeak-data`.
///
/// Unpacked from the `espeak-data.tgz` resource (tar.gz) on first run; the
/// marker file inside tells whether the unpack is complete. Missing resource →
/// `Err` (the caller degrades: phonetic matching off).
pub fn ensure_espeak_data(resource_dir: &Path, app_data: &Path) -> Result<PathBuf, String> {
    let out_dir = app_data.join("models").join("espeak-data");
    let marker = out_dir.join(ESPEAK_MARKER);
    if marker.exists() && std::fs::metadata(&marker).map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(out_dir);
    }

    let tgz_bytes = match embedded_resource(ESPEAK_DATA) {
        Some(b) => std::borrow::Cow::Borrowed(b),
        None => std::borrow::Cow::Owned(
            std::fs::read(resource_dir.join(ESPEAK_DATA))
                .map_err(|e| format!("espeak data resource {ESPEAK_DATA}: {e}"))?,
        ),
    };
    let mut decoder = GzDecoder::new(tgz_bytes.as_ref());
    let mut archive = Vec::new();
    decoder
        .read_to_end(&mut archive)
        .map_err(|e| format!("gunzip {ESPEAK_DATA} (corrupt archive?): {e}"))?;

    // Unpack into a temp dir, then swap into place (atomic-ish).
    let tmp_dir = app_data.join("models").join("espeak-data.tmp");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("espeak data dir: {e}"))?;

    let mut tar = tar::Archive::new(archive.as_slice());
    let mut count = 0usize;
    for entry in tar
        .entries()
        .map_err(|e| format!("espeak data tar: {e}"))?
    {
        let mut entry = entry.map_err(|e| format!("espeak data tar entry: {e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("espeak data tar path: {e}"))?
            .to_path_buf();
        // Reject absolute paths and ".." components (malicious archives).
        if path.is_absolute() || path.components().any(|c| c == std::path::Component::ParentDir) {
            return Err(format!("espeak data tar: unsafe path {path:?}"));
        }
        let dest = tmp_dir.join(&path);
        if entry.header().entry_type().is_dir() {
            std::fs::create_dir_all(&dest).map_err(|e| format!("mkdir {dest:?}: {e}"))?;
        } else {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {parent:?}: {e}"))?;
            }
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| format!("read {path:?}: {e}"))?;
            std::fs::write(&dest, &buf).map_err(|e| format!("write {dest:?}: {e}"))?;
            count += 1;
        }
    }
    if count == 0 {
        return Err(format!("{ESPEAK_DATA} contains no files"));
    }

    // Swap: remove the old dir (if any), rename tmp → final.
    let _ = std::fs::remove_dir_all(&out_dir);
    std::fs::rename(&tmp_dir, &out_dir).map_err(|e| format!("rename espeak-data: {e}"))?;
    log::info!("tinydict: espeak data unpacked ({count} files)");
    Ok(out_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sanity check for the self-contained build: every resource must be
    /// embedded and non-trivial. Only compiled with the feature on; run via
    /// `cargo test -p tinydict-core --features embedded-models -- --ignored`.
    /// (The other bundle tests exercise the resource_dir path with the feature
    /// off, which is the default `cargo test` configuration.)
    #[cfg(feature = "embedded-models")]
    #[test]
    #[ignore]
    fn embedded_resources_present() {
        let names = [
            "en-ru-uk.tzf.gz",
            "silero_vad.onnx.gz",
            "tinylid.bin.gz",
            "tinypar.tpar.gz",
            "espeak-data.tgz",
        ];
        for name in names {
            let b = embedded_resource(name).unwrap_or_else(|| panic!("{name} not embedded"));
            assert!(b.len() > 1024, "{name} embedded but too small: {} bytes", b.len());
        }
    }

    #[test]
    fn ensure_models_gunzips() {
        let dir = std::env::temp_dir().join("tinydict-bundle-test");
        let _ = std::fs::remove_dir_all(&dir);
        let res = dir.join("res");
        let app = dir.join("app");
        std::fs::create_dir_all(&res).unwrap();

        // Mini gzip file from a string.
        let mut enc = flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        );
        std::io::Write::write_all(&mut enc, b"hello models").unwrap();
        let gz = enc.finish().unwrap();

        for (gz_name, _) in MODELS {
            std::fs::write(res.join(gz_name), &gz).unwrap();
        }

        let paths = ensure_models(&res, &app).unwrap();
        for p in paths.all() {
            assert!(p.exists(), "{} missing", p.display());
            assert_eq!(std::fs::read(p).unwrap(), b"hello models");
        }
        // Second call — idempotent.
        let paths2 = ensure_models(&res, &app).unwrap();
        assert_eq!(paths2.asr, paths.asr);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_models_corrupt_gz() {
        let dir = std::env::temp_dir().join("tinydict-bundle-test2");
        let _ = std::fs::remove_dir_all(&dir);
        let res = dir.join("res");
        let app = dir.join("app");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(res.join("en-ru-uk.tzf.gz"), b"not gzip at all").unwrap();
        for (gz_name, _) in MODELS {
            if gz_name != "en-ru-uk.tzf.gz" {
                let mut enc =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                std::io::Write::write_all(&mut enc, b"x").unwrap();
                std::fs::write(res.join(gz_name), enc.finish().unwrap()).unwrap();
            }
        }
        assert!(ensure_models(&res, &app).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_espeak_data_unpacks_tar() {
        let dir = std::env::temp_dir().join("tinydict-bundle-espeak-test");
        let _ = std::fs::remove_dir_all(&dir);
        let res = dir.join("res");
        let app = dir.join("app");
        std::fs::create_dir_all(&res).unwrap();

        // Build a mini tar.gz: phondata + lang/gmw/en + en_dict.
        let mut enc =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut tar = tar::Builder::new(&mut enc);
            let base = std::env::temp_dir().join("tinydict-bundle-espeak-src");
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(base.join("lang/gmw")).unwrap();
            std::fs::write(base.join("phondata"), b"PHDATA").unwrap();
            std::fs::write(base.join("lang/gmw/en"), b"LANG EN").unwrap();
            std::fs::write(base.join("en_dict"), b"DICT EN").unwrap();
            tar.append_dir_all(".", &base).unwrap();
            tar.finish().unwrap();
        }
        std::fs::write(res.join(ESPEAK_DATA), enc.finish().unwrap()).unwrap();

        let out = ensure_espeak_data(&res, &app).unwrap();
        assert_eq!(std::fs::read(out.join("phondata")).unwrap(), b"PHDATA");
        assert_eq!(std::fs::read(out.join("lang/gmw/en")).unwrap(), b"LANG EN");
        assert_eq!(std::fs::read(out.join("en_dict")).unwrap(), b"DICT EN");

        // Second call — idempotent (marker present).
        let out2 = ensure_espeak_data(&res, &app).unwrap();
        assert_eq!(out, out2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_espeak_data_missing_resource() {
        let dir = std::env::temp_dir().join("tinydict-bundle-espeak-test2");
        let _ = std::fs::remove_dir_all(&dir);
        let res = dir.join("res");
        std::fs::create_dir_all(&res).unwrap();
        assert!(ensure_espeak_data(&res, &dir.join("app")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}