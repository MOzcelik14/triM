//! Native MP4 export path powered by **prisM. Engine** (`ExportSession`).
//!
//! Uses a strangler pattern: handles simple single-clip cut-only MP4 exports
//! natively without spawning FFmpeg, returning `Ok(false)` for complex timelines,
//! color/audio effects, or unsupported codecs so `ExportRunner` falls back to FFmpeg.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

use media_codecs::DecodedFrame;
use media_core::{MediaError, MediaType, TimeBase, Timestamp};
use media_engine::{CancellationToken, ExportConfig, ExportSession, MediaSession};
use media_video::{
    scale_video_frame_pooled, FramePool, PixelFormat, ScaleAlgorithm, VideoFramePool,
};
use trim_core::clip::Clip;
use trim_core::project::Project;
use trim_core::track::TrackType;

use crate::presets::{ExportPreset, LoudnessNorm};
use crate::runner::ExportMessage;

fn export_pool() -> &'static VideoFramePool {
    static POOL: OnceLock<VideoFramePool> = OnceLock::new();
    POOL.get_or_init(|| VideoFramePool::new(8, 128 * 1024 * 1024))
}

fn is_plain_clip(clip: &Clip) -> bool {
    !clip.reverse
        && (clip.speed - 1.0).abs() < 1e-4
        && clip.fade_in == 0.0
        && clip.fade_out == 0.0
        && clip.transition_in.is_none()
        && clip.transition_out.is_none()
        && clip.brightness == 0.0
        && (clip.contrast - 1.0).abs() < 1e-4
        && (clip.saturation - 1.0).abs() < 1e-4
        && (clip.gamma - 1.0).abs() < 1e-4
        && clip.temperature == 0.0
        && clip.tint == 0.0
        && clip.custom_lut_path.is_none()
        && !clip.muted
        && (clip.volume - 1.0).abs() < 1e-4
}

/// Attempts a native **prisM. Engine** MP4 export for simple single-clip timelines.
///
/// Returns `Ok(true)` when export completed natively, `Ok(false)` when FFmpeg
/// fallback is required, or `Err(msg)` on cancellation or fatal I/O failure.
pub fn try_export_mp4_prism(
    project: &Project,
    preset: &ExportPreset,
    output_path: &str,
    range: Option<(f64, f64)>,
    cancel: &AtomicBool,
    tx: &Sender<ExportMessage>,
) -> Result<bool, String> {
    if !output_path.to_ascii_lowercase().ends_with(".mp4") {
        return Ok(false);
    }
    if preset.video_codec != "libx264" || preset.loudness_norm != LoudnessNorm::Off {
        return Ok(false);
    }

    let active_clips: Vec<(&trim_core::track::Track, &Clip)> = project
        .timeline
        .tracks
        .iter()
        .filter(|t| t.visible && !t.muted)
        .flat_map(|t| t.clips.iter().map(move |c| (t, c)))
        .collect();

    if active_clips.len() != 1 {
        return Ok(false);
    }
    let (track, clip) = active_clips[0];
    if track.track_type != TrackType::Video || !is_plain_clip(clip) {
        return Ok(false);
    }

    let Some(media_item) = project.media_pool.get(&clip.media_id) else {
        return Ok(false);
    };

    let mut session = match MediaSession::open_path_builtin(&media_item.file_path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(false),
        Err(err) => return Err(err.to_string()),
    };

    let info = session.media_info().clone();
    let Some(video_stream) = info
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
    else {
        return Ok(false);
    };
    if !session.has_decoder(video_stream.id) {
        return Ok(false);
    }

    let audio_stream = info
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Audio)
        .cloned();
    if let Some(ref au) = audio_stream {
        if !session.has_decoder(au.id) {
            return Ok(false);
        }
    }

    let Some(vp) = video_stream.codec.video.as_ref() else {
        return Ok(false);
    };
    let target_w = (preset.width.unwrap_or(vp.width) & !1).max(2);
    let target_h = (preset.height.unwrap_or(vp.height) & !1).max(2);
    let (fps_num, fps_den) = if let Some(fps) = preset.fps.filter(|f| *f > 0.0) {
        ((fps.round() as u32).max(1), 1)
    } else {
        vp.frame_rate
            .filter(|r| r.num > 0 && r.den > 0)
            .map(|r| (r.num as u32, r.den as u32))
            .unwrap_or((30, 1))
    };

    let clip_dur = (clip.timeline_out - clip.timeline_in).max(0.0);
    let (start_offset, export_dur) = match range {
        Some((r_in, r_out)) => {
            let s = (r_in - clip.timeline_in).max(0.0);
            let e = (r_out - clip.timeline_in).min(clip_dur);
            if e <= s {
                return Ok(false);
            }
            (clip.source_in + s, e - s)
        }
        None => (clip.source_in, clip_dur),
    };
    let end_source = start_offset + export_dur;

    if start_offset > 0.05 {
        let target_us = (start_offset * 1_000_000.0).round() as i64;
        let seek_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
            .rescale_to(video_stream.time_base)
            .unwrap_or_else(|| Timestamp::new(0, video_stream.time_base));
        if session.seek_keyframe(video_stream.id, seek_ts).is_err() {
            return Ok(false);
        }
    }

    let mut cfg = ExportConfig::new(target_w, target_h, fps_num, fps_den);
    if audio_stream.is_none() {
        cfg.audio = None;
    }

    let out_path = Path::new(output_path);
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let _ = tx.send(ExportMessage::Status(
        "prisM. Engine ile dışa aktarılıyor...".to_string(),
    ));

    let mut exporter = ExportSession::create(out_path, cfg).map_err(|e| e.to_string())?;
    let token = CancellationToken::new();
    let pool = export_pool();
    let audio_id = audio_stream.as_ref().map(|s| s.id);
    let mut pushed_any = false;

    loop {
        if cancel.load(Ordering::SeqCst) {
            token.cancel();
            drop(exporter);
            let _ = std::fs::remove_file(out_path);
            return Err("Dışa aktarma iptal edildi.".to_string());
        }

        match session.next_frame() {
            Ok((sid, DecodedFrame::Video(vf))) if sid == video_stream.id => {
                let pts_secs = vf
                    .info
                    .pts
                    .and_then(|p| {
                        Timestamp::new(p, vf.info.time_base)
                            .rescale_to(TimeBase::MICROSECONDS)
                            .map(|t| t.value as f64 / 1_000_000.0)
                    })
                    .unwrap_or(0.0);
                if pts_secs < start_offset - 0.001 {
                    continue;
                }
                if export_dur > 0.0 && pts_secs > end_source {
                    break;
                }
                if vf.format != PixelFormat::Yuv420p {
                    drop(exporter);
                    let _ = std::fs::remove_file(out_path);
                    return Ok(false);
                }

                if vf.width == target_w && vf.height == target_h {
                    exporter
                        .push_video(&vf, Some(&token))
                        .map_err(|e| e.to_string())?;
                } else {
                    let scaled = scale_video_frame_pooled(
                        &vf,
                        target_w,
                        target_h,
                        ScaleAlgorithm::Bilinear,
                        pool,
                    )
                    .map_err(|e| e.to_string())?;
                    let res = exporter.push_video(&scaled, Some(&token));
                    pool.release(scaled);
                    res.map_err(|e| e.to_string())?;
                }
                pushed_any = true;
                if export_dur > 0.0 {
                    let pct =
                        (((pts_secs - start_offset) / export_dur) * 100.0).clamp(0.0, 99.0) as f32;
                    let _ = tx.send(ExportMessage::Progress(pct));
                }
            }
            Ok((sid, DecodedFrame::Audio(af))) if audio_id == Some(sid) => {
                let pts_secs = af
                    .info
                    .pts
                    .and_then(|p| {
                        Timestamp::new(p, af.info.time_base)
                            .rescale_to(TimeBase::MICROSECONDS)
                            .map(|t| t.value as f64 / 1_000_000.0)
                    })
                    .unwrap_or(0.0);
                if pts_secs < start_offset - 0.001 {
                    continue;
                }
                if export_dur > 0.0 && pts_secs > end_source {
                    continue;
                }
                exporter
                    .push_audio(&af, Some(&token))
                    .map_err(|e| e.to_string())?;
                pushed_any = true;
            }
            Ok(_) => {}
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                if !pushed_any =>
            {
                drop(exporter);
                let _ = std::fs::remove_file(out_path);
                return Ok(false);
            }
            Err(err) => {
                drop(exporter);
                let _ = std::fs::remove_file(out_path);
                return Err(err.to_string());
            }
        }
    }

    exporter.finish(Some(&token)).map_err(|e| e.to_string())?;
    let _ = tx.send(ExportMessage::Progress(100.0));
    log::info!("prisM. Engine: exported {}", output_path);
    Ok(true)
}
