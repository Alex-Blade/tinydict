//! Resampler: arbitrary rate → 16 kHz mono (windowed sinc interpolator).
//!
//! The plan allows "rubato/a simple resampler"; we use our own windowed-sinc:
//! deterministic, dependency-free, of sufficient quality for voice
//! ASR (band up to 8 kHz). Tests are in `#[cfg(test)]` below.

use std::f64::consts::PI;

/// Number of taps per output sample (Hamming window ±TAP_SEMIPLE).
const TAPS: usize = 16; // HALF-WIDTH in source samples

/// Resamples mono audio from `src_rate` to `dst_rate` (for ASR: → 16 000).
///
/// When `src_rate == dst_rate` returns a copy of the input. When `dst_rate > src_rate`
/// (unlikely for microphones) the same algorithm works as an upsampler.
pub fn resample(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == dst_rate || input.is_empty() {
        return input.to_vec();
    }
    let src = src_rate as f64;
    let dst = dst_rate as f64;
    let ratio = src / dst; // source samples per output sample
    let out_len = ((input.len() as f64) / ratio).ceil() as usize;
    // Spectrum cutoff: on downsampling — half of the target rate (picked relative
    // to the input), on upsampling — half of the input.
    let cutoff = if src > dst { dst / 2.0 } else { src / 2.0 };
    let w = 2.0 * PI * cutoff / src; // normalized cutoff frequency (rad/sample)

    let mut out = Vec::with_capacity(out_len);
    for n in 0..out_len {
        let center = n as f64 * ratio;
        let mut acc = 0.0f64;
        let base = center.floor() as i64;
        for k in -(TAPS as i64)..=(TAPS as i64) {
            let idx = base + k;
            if idx < 0 || idx as usize >= input.len() {
                continue;
            }
            let d = (idx as f64) - center; // offset in source samples
            // Windowed sinc: sin(w·d)/(w·d) · Hamming window (peak 1.0 at the center).
            let x = d * w;
            let kernel = if x.abs() < 1e-12 {
                1.0
            } else {
                x.sin() / x
            };
            let window = 0.54 + 0.46 * (PI * d / (TAPS as f64)).cos();
            acc += input[idx as usize] as f64 * kernel * window;
        }
        out.push(acc.clamp(-1.0, 1.0) as f32);
    }
    out
}

/// Downmix from multiple channels to mono (averaging frames).
pub fn downmix_to_mono(input: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return input.to_vec();
    }
    input
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f32, secs: f32) -> Vec<f32> {
        let n = (rate as f64 * secs as f64) as usize;
        (0..n)
            .map(|i| (2.0 * PI * freq as f64 * i as f64 / rate as f64).sin() as f32)
            .collect()
    }

    #[test]
    fn passthrough_same_rate() {
        let x = sine(16_000, 440.0, 0.1);
        let y = resample(&x, 16_000, 16_000);
        assert_eq!(x, y);
    }

    #[test]
    fn length_48k_to_16k() {
        let x = sine(48_000, 440.0, 1.0);
        let y = resample(&x, 48_000, 16_000);
        // 1 second at 48k → ~16k samples (±a couple from ceil/windows).
        assert!((y.len() as i64 - 16_000).unsigned_abs() <= 40, "len={}", y.len());
    }

    #[test]
    fn frequency_preserved_48k_to_16k() {
        // A 1 kHz sine at 48k → after resampling still ~1 kHz at 16k.
        let x = sine(48_000, 1_000.0, 0.5);
        let y = resample(&x, 48_000, 16_000);
        // Counting zero crossings (bottom-up crossings) → frequency estimate.
        let mut crossings = 0;
        for w in y.windows(2) {
            if w[0] <= 0.0 && w[1] > 0.0 {
                crossings += 1;
            }
        }
        let est_hz = crossings as f32 / (y.len() as f32 / 16_000.0);
        assert!(
            (est_hz - 1_000.0).abs() < 60.0,
            "estimated {est_hz} Hz, expected ~1000"
        );
    }

    #[test]
    fn anti_alias_48k_to_16k() {
        // A 12 kHz sine at 48k (above the 8 kHz band of the target) must be
        // suppressed: the output energy is much less than the input energy.
        let x = sine(48_000, 12_000.0, 0.5);
        let y = resample(&x, 48_000, 16_000);
        let e_in: f64 = x.iter().map(|v| (*v as f64).powi(2)).sum();
        let e_out: f64 = y.iter().map(|v| (*v as f64).powi(2)).sum();
        assert!(
            e_out < e_in * 0.05,
            "out/in energy ratio too high: {} / {}",
            e_out,
            e_in
        );
    }

    #[test]
    fn downmix_stereo_to_mono() {
        let x = vec![1.0, -1.0, 0.5, 0.5, 0.25, -0.25];
        let y = downmix_to_mono(&x, 2);
        assert_eq!(y, vec![0.0, 0.5, 0.0]);
    }

    #[test]
    fn empty_input() {
        assert!(resample(&[], 48_000, 16_000).is_empty());
    }
}