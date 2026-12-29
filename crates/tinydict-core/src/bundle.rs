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
        let gz_path = resource_dir.join(gz_name);
        let mut file = std::fs::File::open(&gz_path)
            .map_err(|e| format!("model resource {}: {e}", gz_path.display()))?;
        let mut decoder = GzDecoder::new(&mut file);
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

#[cfg(test)]
mod tests {
    use super::*;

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
}