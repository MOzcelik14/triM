//! Lightweight Auto-Reframe (e.g. 16:9 → 9:16) horizontal subject tracking.
//!
//! Samples low-resolution video frames via `decode_frame_raw_sized` (trying
//! **prisM-Engine** first with FFmpeg fallback) and computes a smoothed horizontal
//! subject center curve combining temporal motion energy and horizontal gradient
//! salience.

use image::RgbaImage;
use std::path::Path;

const SAMPLE_WIDTH: u32 = 160;
const SAMPLE_HEIGHT: u32 = 90;
const MAX_SAMPLES: usize = 120;

/// Single keyframe point along a clip's auto-reframe horizontal pan curve.
#[derive(Debug, Clone, PartialEq)]
pub struct ReframeKeyframe {
    /// Offset in seconds from the start of the clip (`timeline_in`).
    pub time_offset: f64,
    /// Estimated horizontal subject center in `[0.0, 1.0]` (`0.5` = frame center).
    pub normalized_center_x: f32,
}

/// Estimates the horizontal subject center in `[0.0, 1.0]` for a frame.
///
/// Combines horizontal spatial gradient energy (keeps static subjects anchored)
/// with temporal motion energy against `prev` when available.
pub fn estimate_subject_center_x(curr: &RgbaImage, prev: Option<&RgbaImage>) -> f32 {
    let (w, h) = curr.dimensions();
    if w < 3 || h < 2 {
        return 0.5;
    }

    let prev_same_size = prev.filter(|p| p.dimensions() == (w, h));
    let wf = w as f32;
    let mut column_energy = vec![0.0_f32; w as usize];

    for y in 1..(h - 1) {
        for x in 1..(w - 1) {
            let l_left = pixel_luma(curr, x - 1, y);
            let l_right = pixel_luma(curr, x + 1, y);
            let l_up = pixel_luma(curr, x, y - 1);
            let l_down = pixel_luma(curr, x, y + 1);
            let spatial = (l_right - l_left).abs() + (l_down - l_up).abs();

            let motion = if let Some(p) = prev_same_size {
                (pixel_luma(curr, x, y) - pixel_luma(p, x, y)).abs()
            } else {
                0.0
            };

            let energy = if prev_same_size.is_some() {
                0.65 * motion + 0.35 * spatial
            } else {
                spatial
            };

            if energy > 4.0 {
                if let Some(slot) = column_energy.get_mut(x as usize) {
                    *slot += energy;
                }
            }
        }
    }

    // Apply a mild Gaussian-like center prior so uniform noise never drags the crop to an edge.
    let mut weighted_sum = 0.0_f32;
    let mut weight_total = 0.0_f32;
    for (x, &e) in column_energy.iter().enumerate() {
        let nx = (x as f32 + 0.5) / wf;
        let dist = nx - 0.5;
        let prior = 1.0 - 0.25 * (dist * dist * 4.0).clamp(0.0, 1.0);
        let w_e = e * prior;
        weighted_sum += nx * w_e;
        weight_total += w_e;
    }

    if weight_total <= 1e-3 {
        return 0.5;
    }

    // If energy is very spread out (low peak-to-mean contrast), pull gently back toward center.
    let mean_e = weight_total / wf;
    let peak_e = column_energy.iter().copied().fold(0.0_f32, f32::max);
    let confidence = if mean_e > 1e-3 {
        ((peak_e / mean_e - 1.2) / 3.0).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let raw_cx = (weighted_sum / weight_total).clamp(0.0, 1.0);
    (0.5 + (raw_cx - 0.5) * confidence).clamp(0.0, 1.0)
}

/// Smooths a sequence of raw `(time_offset, center_x)` samples with exponential moving
/// average filtering and drops redundant intermediate keyframes within a small deadzone.
pub fn smooth_reframe_centers(samples: &[(f64, f32)], alpha: f32) -> Vec<ReframeKeyframe> {
    if samples.is_empty() {
        return Vec::new();
    }
    let a = alpha.clamp(0.05, 1.0);
    let mut ema = samples[0].1.clamp(0.0, 1.0);
    let mut smoothed: Vec<ReframeKeyframe> = Vec::with_capacity(samples.len());

    for (idx, &(t, raw_cx)) in samples.iter().enumerate() {
        let clamped = raw_cx.clamp(0.0, 1.0);
        if idx == 0 {
            ema = clamped;
        } else {
            ema += a * (clamped - ema);
        }
        smoothed.push(ReframeKeyframe {
            time_offset: t.max(0.0),
            normalized_center_x: ema.clamp(0.0, 1.0),
        });
    }

    if smoothed.len() <= 2 {
        return smoothed;
    }

    // Keep endpoints plus points where the pan curve moved noticeably.
    let deadzone = 0.025_f32;
    let mut reduced = Vec::with_capacity(smoothed.len());
    reduced.push(smoothed[0].clone());
    let mut last_kept = smoothed[0].normalized_center_x;

    for kf in smoothed.iter().take(smoothed.len() - 1).skip(1) {
        if (kf.normalized_center_x - last_kept).abs() >= deadzone {
            reduced.push(kf.clone());
            last_kept = kf.normalized_center_x;
        }
    }
    if let Some(last) = smoothed.last() {
        reduced.push(last.clone());
    }
    reduced
}

/// Samples frames across `[source_in, source_out]` and computes a smoothed horizontal
/// auto-reframe curve with offsets relative to `0.0` (the start of the clip).
pub fn analyze_auto_reframe<P: AsRef<Path>>(
    file_path: P,
    source_in: f64,
    source_out: f64,
    sample_interval_secs: f64,
) -> Result<Vec<ReframeKeyframe>, String> {
    let path = file_path.as_ref();
    if !path.is_file() {
        return Err("Kaynak video dosyası bulunamadı".to_string());
    }

    let s_in = source_in.max(0.0);
    let duration = (source_out - s_in).max(0.0);
    if duration <= 0.05 {
        return Ok(vec![ReframeKeyframe {
            time_offset: 0.0,
            normalized_center_x: 0.5,
        }]);
    }

    let base_interval = if sample_interval_secs.is_finite() {
        sample_interval_secs.clamp(0.25, 2.0)
    } else {
        0.5
    };
    let step = base_interval.max(duration / (MAX_SAMPLES.saturating_sub(1) as f64));
    let sample_count = ((duration / step).ceil() as usize + 1).clamp(2, MAX_SAMPLES);

    let mut samples: Vec<(f64, f32)> = Vec::with_capacity(sample_count);
    let mut prev_frame: Option<RgbaImage> = None;

    for i in 0..sample_count {
        let offset = if i + 1 == sample_count {
            duration
        } else {
            (i as f64 * step).min(duration)
        };
        let src_t = s_in + offset;
        let Some(frame) =
            crate::video::decode_frame_raw_sized(path, src_t, SAMPLE_WIDTH, SAMPLE_HEIGHT)
        else {
            continue;
        };
        let cx = estimate_subject_center_x(&frame, prev_frame.as_ref());
        samples.push((offset, cx));
        prev_frame = Some(frame);
    }

    if samples.is_empty() {
        return Err("Otomatik kadrajlama için video karesi okunamadı".to_string());
    }

    Ok(smooth_reframe_centers(&samples, 0.35))
}

#[inline]
fn pixel_luma(img: &RgbaImage, x: u32, y: u32) -> f32 {
    let p = img.get_pixel(x, y).0;
    0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn blank_frame_centers_at_half() {
        let img = RgbaImage::from_pixel(160, 90, Rgba([40, 40, 40, 255]));
        let cx = estimate_subject_center_x(&img, None);
        assert!((cx - 0.5).abs() < 0.01, "expected ~0.5, got {cx}");
    }

    #[test]
    fn off_center_detailed_subject_pulls_toward_subject() {
        let mut img = RgbaImage::from_pixel(160, 90, Rgba([20, 20, 20, 255]));
        // Draw a high-contrast checkerboard block on the right side (x in 115..140).
        for y in 20..70 {
            for x in 115..140 {
                let v = if (x + y) % 2 == 0 { 240 } else { 10 };
                img.put_pixel(x, y, Rgba([v, v, v, 255]));
            }
        }
        let cx = estimate_subject_center_x(&img, None);
        assert!(cx > 0.65, "expected subject on right (>0.65), got {cx}");
    }

    #[test]
    fn moving_subject_tracks_motion_region() {
        let prev = RgbaImage::from_pixel(160, 90, Rgba([30, 30, 30, 255]));
        let mut curr = prev.clone();
        for y in 25..65 {
            for x in 20..45 {
                curr.put_pixel(x, y, Rgba([220, 220, 220, 255]));
            }
        }
        let cx = estimate_subject_center_x(&curr, Some(&prev));
        assert!(
            cx < 0.35,
            "expected moving subject on left (<0.35), got {cx}"
        );
    }

    #[test]
    fn smoothing_reduces_jitter_and_clamps() {
        let samples = vec![(0.0, 0.2), (0.5, 0.21), (1.0, 0.2), (1.5, 0.8), (2.0, 1.4)];
        let kfs = smooth_reframe_centers(&samples, 0.35);
        assert!(kfs.len() >= 2);
        assert_eq!(kfs.first().map(|k| k.time_offset), Some(0.0));
        assert_eq!(kfs.last().map(|k| k.time_offset), Some(2.0));
        for kf in &kfs {
            assert!((0.0..=1.0).contains(&kf.normalized_center_x));
        }
    }
}
