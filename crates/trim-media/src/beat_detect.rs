//! Audio rhythm / beat onset detection and BPM estimation powered by **prisM. Engine**
//! with automatic FFmpeg PCM fallback.

use crate::ffmpeg::{ffmpeg_cmd, run_command_bounded};
use std::path::Path;

/// Target analysis sample rate (Hz) — sufficient for percussive transients & low-end kicks
/// while keeping CPU and memory footprint small.
const ANALYSIS_SAMPLE_RATE: u32 = 22_050;
/// Maximum PCM bytes read from FFmpeg fallback (~25 minutes mono 16-bit at 22.05 kHz).
const MAX_FALLBACK_PCM_BYTES: usize = 64 * 1024 * 1024;
/// Minimum spacing between two consecutive detected beats (seconds, ~272 BPM ceiling).
const MIN_INTER_BEAT_SECS: f64 = 0.22;

/// Detected rhythmic beat positions and estimated tempo for an audio region.
#[derive(Debug, Clone, PartialEq)]
pub struct BeatAnalysisResult {
    /// Detected beat timestamps in source seconds (relative to 0.0 of the source file).
    pub beat_times: Vec<f64>,
    /// Estimated tempo in beats per minute (BPM), folded into `[70.0, 180.0]` when periodic.
    pub estimated_bpm: Option<f32>,
}

/// Detects rhythmic beat onsets and estimates BPM from normalized mono `f32` PCM samples.
///
/// - `sensitivity` in `[0.0, 1.0]` controls adaptive peak thresholding (default `0.5`; higher values
///   detect subtler beats, lower values keep only the strongest downbeats/kicks).
pub fn detect_beats_from_mono_pcm(
    samples: &[f32],
    sample_rate: u32,
    start_offset_secs: f64,
    sensitivity: f32,
) -> BeatAnalysisResult {
    if samples.is_empty() || sample_rate < 1_000 {
        return BeatAnalysisResult {
            beat_times: Vec::new(),
            estimated_bpm: None,
        };
    }

    let sr = sample_rate as f64;
    let hop = ((sample_rate / 100) as usize).max(1); // 10 ms hop
    let win = ((sample_rate / 50) as usize).max(hop); // 20 ms window
    if samples.len() < win {
        return BeatAnalysisResult {
            beat_times: Vec::new(),
            estimated_bpm: None,
        };
    }

    let num_frames = (samples.len() - win) / hop + 1;
    if num_frames < 4 {
        return BeatAnalysisResult {
            beat_times: Vec::new(),
            estimated_bpm: None,
        };
    }

    // 1-pole low-pass filter (~180 Hz) to emphasize kick/bass transients alongside broadband energy.
    let rc = 1.0_f32 / (2.0 * std::f32::consts::PI * 180.0);
    let dt = 1.0_f32 / (sample_rate as f32);
    let lp_alpha = dt / (rc + dt);
    let mut lp_state = 0.0_f32;
    let mut low_passed = Vec::with_capacity(samples.len());
    for &s in samples {
        let clamped = if s.is_finite() { s } else { 0.0 };
        lp_state += lp_alpha * (clamped - lp_state);
        low_passed.push(lp_state);
    }

    let mut log_energy = Vec::with_capacity(num_frames);
    let mut max_rms = 0.0_f32;
    for frame_idx in 0..num_frames {
        let start = frame_idx * hop;
        let end = start + win;
        let mut full_sq = 0.0_f32;
        let mut bass_sq = 0.0_f32;
        if let (Some(full_slice), Some(bass_slice)) =
            (samples.get(start..end), low_passed.get(start..end))
        {
            for (&s, &b) in full_slice.iter().zip(bass_slice.iter()) {
                let sf = if s.is_finite() { s } else { 0.0 };
                full_sq += sf * sf;
                bass_sq += b * b;
            }
        }
        let inv_n = 1.0_f32 / (win as f32);
        let full_rms = (full_sq * inv_n).sqrt();
        let bass_rms = (bass_sq * inv_n).sqrt();
        if full_rms > max_rms {
            max_rms = full_rms;
        }
        let combined = 0.65 * bass_rms + 0.35 * full_rms;
        log_energy.push((1.0_f32 + 100.0 * combined).ln());
    }

    // Reject near-silent audio (< -48 dBFS peak RMS).
    if max_rms < 0.004 {
        return BeatAnalysisResult {
            beat_times: Vec::new(),
            estimated_bpm: None,
        };
    }

    // Half-wave rectified onset flux (positive energy increases only).
    let mut flux = vec![0.0_f32; num_frames];
    for i in 1..num_frames {
        let diff = log_energy[i] - log_energy[i - 1];
        if diff > 0.0 {
            flux[i] = diff;
        }
    }

    let max_flux = flux.iter().copied().fold(0.0_f32, f32::max);
    if max_flux < 0.02 {
        return BeatAnalysisResult {
            beat_times: Vec::new(),
            estimated_bpm: None,
        };
    }

    // Adaptive local threshold over +/- 25 hops (+/- 250 ms).
    let sens = sensitivity.clamp(0.0, 1.0);
    // k ranges from ~2.1 (low sensitivity) down to ~0.9 (high sensitivity).
    let std_mult = 2.1_f32 - 1.2 * sens;
    let abs_floor = (max_flux * (0.14 - 0.08 * sens)).max(0.02);
    let half_ctx = 25usize;
    let min_hop_gap = ((MIN_INTER_BEAT_SECS * sr) / (hop as f64)).round() as usize;

    let mut beat_times = Vec::new();
    let mut last_beat_idx: Option<usize> = None;

    for i in 1..num_frames.saturating_sub(1) {
        let v = flux[i];
        if v < abs_floor {
            continue;
        }
        // Strict local maximum within +/- 2 hops.
        let lo = i.saturating_sub(2);
        let hi = (i + 2).min(num_frames - 1);
        let is_peak = (lo..=hi).all(|j| j == i || v >= flux[j]);
        if !is_peak {
            continue;
        }

        let ctx_lo = i.saturating_sub(half_ctx);
        let ctx_hi = (i + half_ctx).min(num_frames - 1);
        let ctx_len = (ctx_hi - ctx_lo + 1) as f32;
        let mut sum = 0.0_f32;
        for &val in &flux[ctx_lo..=ctx_hi] {
            sum += val;
        }
        let mean = sum / ctx_len;
        let mut var_sum = 0.0_f32;
        for &val in &flux[ctx_lo..=ctx_hi] {
            let d = val - mean;
            var_sum += d * d;
        }
        let std_dev = (var_sum / ctx_len).sqrt();
        let threshold = (mean + std_mult * std_dev).max(abs_floor);
        if v < threshold {
            continue;
        }

        if let Some(prev) = last_beat_idx {
            if i.saturating_sub(prev) < min_hop_gap {
                continue;
            }
        }

        last_beat_idx = Some(i);
        let t_secs = start_offset_secs + ((i * hop) as f64) / sr;
        beat_times.push(t_secs);
    }

    let estimated_bpm = estimate_bpm_from_beats(&beat_times);
    BeatAnalysisResult {
        beat_times,
        estimated_bpm,
    }
}

fn estimate_bpm_from_beats(beat_times: &[f64]) -> Option<f32> {
    if beat_times.len() < 3 {
        return None;
    }
    let mut intervals: Vec<f64> = beat_times
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|&dt| (0.20..=2.0).contains(&dt))
        .collect();
    if intervals.len() < 2 {
        return None;
    }
    intervals.sort_by(f64::total_cmp);
    let median = intervals[intervals.len() / 2];
    if median <= 1e-6 {
        return None;
    }
    let mut bpm = 60.0 / median;
    while bpm < 70.0 {
        bpm *= 2.0;
    }
    while bpm > 180.0 {
        bpm *= 0.5;
    }
    Some((bpm as f32).clamp(50.0, 220.0))
}

/// Decodes audio within `[source_in, source_out]` from `media_path` (using **prisM. Engine**
/// first with FFmpeg fallback) and detects rhythmic beats + estimated BPM.
pub fn detect_beats_in_file(
    media_path: &Path,
    source_in: f64,
    source_out: f64,
    sensitivity: f32,
) -> Result<BeatAnalysisResult, String> {
    if !media_path.exists() {
        return Err(format!("Dosya bulunamadı: {}", media_path.display()));
    }
    let start_s = source_in.max(0.0);
    let dur_s = (source_out - start_s).max(0.0);
    if dur_s < 0.25 {
        return Ok(BeatAnalysisResult {
            beat_times: Vec::new(),
            estimated_bpm: None,
        });
    }

    // 1. Native prisM. Engine audio extraction path (zero subprocess overhead).
    if let Ok(Some(stereo_pcm)) = crate::prism_backend::extract_audio_stereo_pcm_prism(
        media_path,
        ANALYSIS_SAMPLE_RATE,
        Some(start_s),
        Some(dur_s),
    ) {
        let mono: Vec<f32> = stereo_pcm
            .iter()
            .map(|&[l, r]| ((f32::from(l) + f32::from(r)) * 0.5) / 32768.0)
            .collect();
        let res = detect_beats_from_mono_pcm(&mono, ANALYSIS_SAMPLE_RATE, start_s, sensitivity);
        log::info!(
            "prisM. Engine: detected {} beat(s) (BPM: {:?}) in {}",
            res.beat_times.len(),
            res.estimated_bpm,
            media_path.display()
        );
        return Ok(res);
    }

    // 2. FFmpeg fallback for containers/codecs not yet handled natively.
    let mut cmd = ffmpeg_cmd();
    cmd.args(["-hide_banner", "-v", "error", "-protocol_whitelist", "file"])
        .arg("-ss")
        .arg(format!("{:.3}", start_s))
        .arg("-t")
        .arg(format!("{:.3}", dur_s));

    if let Some(info) = crate::analyzer::detect_forced_pcm_input_codec(media_path) {
        cmd.args(["-c:a", info.codec]);
    }

    cmd.arg("-i").arg(media_path).args([
        "-vn",
        "-ac",
        "1",
        "-ar",
        &ANALYSIS_SAMPLE_RATE.to_string(),
        "-f",
        "s16le",
        "-",
    ]);

    let output = run_command_bounded(
        &mut cmd,
        MAX_FALLBACK_PCM_BYTES,
        std::time::Duration::from_secs(120),
    )
    .map_err(|e| format!("FFmpeg ritim analizi çalıştırılamadı: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "FFmpeg ritim analizi başarısız ({}): {}",
            output.status,
            stderr.trim()
        ));
    }

    let (chunks, _) = output.stdout.as_chunks::<2>();
    let mono: Vec<f32> = chunks
        .iter()
        .map(|&b| f32::from(i16::from_le_bytes(b)) / 32768.0)
        .collect();

    let res = detect_beats_from_mono_pcm(&mono, ANALYSIS_SAMPLE_RATE, start_s, sensitivity);
    log::info!(
        "FFmpeg fallback: detected {} beat(s) (BPM: {:?}) in {}",
        res.beat_times.len(),
        res.estimated_bpm,
        media_path.display()
    );
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_synthetic_120_bpm_kick_train() {
        let sr = 22_050u32;
        let duration_secs = 6.0_f64;
        let total = (sr as f64 * duration_secs) as usize;
        let mut pcm = vec![0.0_f32; total];

        // Synthesize a punchy 65 Hz decaying kick every 0.5s (120 BPM) starting at 0.5s.
        for beat_idx in 1..12 {
            let start_sample = ((beat_idx as f64) * 0.5 * (sr as f64)) as usize;
            let burst_len = (0.08 * (sr as f64)) as usize;
            for k in 0..burst_len {
                if start_sample + k < total {
                    let t = (k as f32) / (sr as f32);
                    let env = (-t * 35.0).exp();
                    let wave = (2.0 * std::f32::consts::PI * 65.0 * t).sin();
                    pcm[start_sample + k] = 0.85 * env * wave;
                }
            }
        }

        let res = detect_beats_from_mono_pcm(&pcm, sr, 1.0, 0.5);
        assert!(
            res.beat_times.len() >= 9 && res.beat_times.len() <= 13,
            "expected ~11 beats, got {}: {:?}",
            res.beat_times.len(),
            res.beat_times
        );
        // Verify first beat aligns with start_offset (1.0) + 0.5s = 1.5s within +/- 30ms.
        assert!(
            (res.beat_times[0] - 1.5).abs() < 0.03,
            "first beat drifted: {}",
            res.beat_times[0]
        );
        let bpm = res.estimated_bpm.expect("estimated BPM");
        assert!(
            (bpm - 120.0).abs() < 3.0,
            "expected ~120 BPM, got {:.1}",
            bpm
        );
    }

    #[test]
    fn silence_and_empty_inputs_return_zero_beats() {
        let empty = detect_beats_from_mono_pcm(&[], 22_050, 0.0, 0.5);
        assert!(empty.beat_times.is_empty());
        assert_eq!(empty.estimated_bpm, None);

        let silent = vec![0.0001_f32; 44_100];
        let res = detect_beats_from_mono_pcm(&silent, 22_050, 0.0, 0.8);
        assert!(res.beat_times.is_empty());
        assert_eq!(res.estimated_bpm, None);

        let bad_sr = detect_beats_from_mono_pcm(&[0.5; 1024], 0, 0.0, 0.5);
        assert!(bad_sr.beat_times.is_empty());
    }
}
