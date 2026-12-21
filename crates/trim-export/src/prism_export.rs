//! Native MP4 export path powered by **prisM. Engine** (`ExportSession`).
//!
//! Uses a strangler pattern: handles plain single-clip and multi-clip cut-concat
//! MP4 exports natively without spawning FFmpeg, returning `Ok(false)` for complex
//! timelines, color/audio effects, transitions, or unsupported codecs so
//! `ExportRunner` falls back cleanly to FFmpeg.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

use media_audio::{
    convert_audio_frame, AudioFrame, ChannelLayout, EbuR128Meter, SampleFormat, SampleLayout,
    SoftLimiter,
};
use media_codecs::DecodedFrame;
use media_core::{CodecId, FrameInfo, MediaError, MediaType, TimeBase, Timestamp};
use media_engine::{
    remux_path_with_options, CancellationToken, ExportConfig, ExportContainer, ExportSession,
    FlacExportSession, MediaSession, OggOpusExportSession, RemuxContainer, RemuxOptions,
    RemuxStats, WavExportSession,
};
use media_video::{
    scale_video_frame_pooled, FramePool, PixelFormat, ScaleAlgorithm, VideoFramePool,
    VideoStabilizer,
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
        && clip.speed > 0.05
        && clip.transition_in.is_none()
        && clip.transition_out.is_none()
        && clip.custom_lut_path.is_none()
        && clip.text_overlay.is_none()
        && clip.keyframes.is_empty()
        && clip.stabilization_strength <= 0.001
}

fn compute_fade_factor(rel_secs: f64, clip_dur: f64, fade_in: f64, fade_out: f64) -> f64 {
    let mut f = 1.0_f64;
    if fade_in > 1e-4 && rel_secs < fade_in {
        f *= (rel_secs / fade_in).clamp(0.0, 1.0);
    }
    if fade_out > 1e-4 {
        let rem = clip_dur - rel_secs;
        if rem < fade_out {
            f *= (rem / fade_out).clamp(0.0, 1.0);
        }
    }
    f
}

#[allow(clippy::too_many_arguments)]
fn apply_video_fade_and_color(
    vf: &mut media_video::VideoFrame,
    fade_factor: f64,
    brightness: f64,
    contrast: f64,
    saturation: f64,
    gamma: f64,
    temperature: f64,
    tint: f64,
) {
    let has_gamma = (gamma - 1.0).abs() > 1e-4 && gamma > 0.01;
    let needs_luma = fade_factor < 0.999
        || brightness.abs() > 1e-4
        || (contrast - 1.0).abs() > 1e-4
        || has_gamma;
    let chroma_scale = fade_factor * saturation.max(0.0);
    let has_wb = temperature.abs() > 1e-4 || tint.abs() > 1e-4;
    let needs_chroma = (chroma_scale - 1.0).abs() > 1e-4 || has_wb;
    if !needs_luma && !needs_chroma {
        return;
    }

    let inv_gamma = if has_gamma { 1.0 / gamma } else { 1.0 };
    let planes = vf.buffer.planes_mut();
    if needs_luma {
        if let Some(y_plane) = planes.get_mut(0) {
            let b_off = brightness * 255.0;
            for px in y_plane.data_mut() {
                let mut v = ((f64::from(*px) - 16.0) * contrast + 16.0 + b_off).clamp(0.0, 255.0);
                if has_gamma {
                    v = (v / 255.0).powf(inv_gamma) * 255.0;
                }
                v *= fade_factor;
                *px = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    if needs_chroma {
        let u_wb = -temperature * 20.0 - tint * 12.0;
        let v_wb = temperature * 20.0 - tint * 12.0;
        for (plane_idx, wb_off) in [(1_usize, u_wb), (2_usize, v_wb)] {
            if let Some(c_plane) = planes.get_mut(plane_idx) {
                for px in c_plane.data_mut() {
                    let v = 128.0 + (f64::from(*px) - 128.0 + wb_off) * chroma_scale;
                    *px = v.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

fn crop_yuv420p_frame(
    vf: media_video::VideoFrame,
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
) -> Result<media_video::VideoFrame, String> {
    if left <= 1e-4 && right <= 1e-4 && top <= 1e-4 && bottom <= 1e-4 {
        return Ok(vf);
    }
    let w = vf.width;
    let h = vf.height;
    if w < 2 || h < 2 || w > 16_384 || h > 16_384 {
        return Err(format!("Geçersiz kare boyutu: {}x{}", w, h));
    }
    let x0 = (((f64::from(w) * f64::from(left.clamp(0.0, 0.9))).round() as u32) & !1)
        .min(w.saturating_sub(2));
    let x1 = (((f64::from(w) * (1.0 - f64::from(right.clamp(0.0, 0.9)))).round() as u32) & !1)
        .max(x0 + 2)
        .min(w);
    let y0 = (((f64::from(h) * f64::from(top.clamp(0.0, 0.9))).round() as u32) & !1)
        .min(h.saturating_sub(2));
    let y1 = (((f64::from(h) * (1.0 - f64::from(bottom.clamp(0.0, 0.9)))).round() as u32) & !1)
        .max(y0 + 2)
        .min(h);
    let cw = (x1 - x0).max(2);
    let ch = (y1 - y0).max(2);
    if cw == w && ch == h {
        return Ok(vf);
    }

    let mut out = media_video::VideoFrame::allocate(cw, ch, PixelFormat::Yuv420p, vf.info)
        .map_err(|e| e.to_string())?;
    let src_planes = vf.buffer.planes();
    let dst_planes = out.buffer.planes_mut();
    if src_planes.len() < 3 || dst_planes.len() < 3 {
        return Err("Eksik YUV420p düzlemi".to_string());
    }
    for p_idx in 0..3 {
        let div = if p_idx == 0 { 1 } else { 2 };
        let sx = (x0 / div) as usize;
        let sy = (y0 / div) as usize;
        let row_w = (cw / div) as usize;
        let row_h = (ch / div) as usize;
        let s_stride = src_planes[p_idx].stride();
        let d_stride = dst_planes[p_idx].stride();
        let s_data = src_planes[p_idx].data();
        let d_data = dst_planes[p_idx].data_mut();
        for r in 0..row_h {
            let s_off = (sy + r)
                .checked_mul(s_stride)
                .and_then(|base| base.checked_add(sx))
                .ok_or_else(|| "Kırpma kaynak ofseti taştı".to_string())?;
            let s_end = s_off
                .checked_add(row_w)
                .ok_or_else(|| "Kırpma kaynak satır sonu taştı".to_string())?;
            let d_off = r
                .checked_mul(d_stride)
                .ok_or_else(|| "Kırpma hedef ofseti taştı".to_string())?;
            let d_end = d_off
                .checked_add(row_w)
                .ok_or_else(|| "Kırpma hedef satır sonu taştı".to_string())?;
            let src_slice = s_data
                .get(s_off..s_end)
                .ok_or_else(|| "Kırpma kaynak düzlemi sınır dışı".to_string())?;
            let dst_slice = d_data
                .get_mut(d_off..d_end)
                .ok_or_else(|| "Kırpma hedef düzlemi sınır dışı".to_string())?;
            dst_slice.copy_from_slice(src_slice);
        }
    }
    Ok(out)
}

fn apply_audio_gain(af: AudioFrame, gain: f64) -> Result<AudioFrame, String> {
    if (gain - 1.0).abs() <= 1e-4 {
        return Ok(af);
    }
    let mut converted = convert_audio_frame(
        &af,
        af.sample_rate,
        af.channel_layout,
        SampleFormat::F32,
        SampleLayout::Planar,
    )
    .map_err(|e| e.to_string())?;
    let g = gain as f32;
    for plane in converted.buffer.planes_mut() {
        for chunk in plane.as_chunks_mut::<4>().0 {
            let s = f32::from_le_bytes(*chunk) * g;
            *chunk = s.to_le_bytes();
        }
    }
    Ok(converted)
}

struct ClipExportPlan {
    file_path: String,
    tl_start: f64,
    source_start: f64,
    source_end: f64,
    clip_dur: f64,
    fade_in: f64,
    fade_out: f64,
    brightness: f64,
    contrast: f64,
    saturation: f64,
    gamma: f64,
    temperature: f64,
    tint: f64,
    crop_left: f32,
    crop_right: f32,
    crop_top: f32,
    crop_bottom: f32,
    speed: f64,
    volume: f64,
    muted: bool,
}

/// Attempts a native **prisM. Engine** MP4 export for plain single-clip or
/// multi-clip cut-concat timelines.
///
/// Returns `Ok(true)` when export completed natively, `Ok(false)` when FFmpeg
/// fallback is required, or `Err(msg)` on cancellation or fatal I/O failure.
/// Performs a lossless keyframe-aligned stream-copy remux (no video/audio re-encoding)
/// from `input_path` to `output_path` using **prisM. Engine**.
pub fn try_lossless_remux_prism(
    input_path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    container: RemuxContainer,
    start_us: Option<i64>,
    end_us: Option<i64>,
    faststart: bool,
    cancel: &AtomicBool,
) -> Result<RemuxStats, String> {
    let token = CancellationToken::new();
    if cancel.load(Ordering::Relaxed) {
        token.cancel();
    }
    let opts = RemuxOptions::new(container)
        .with_faststart(faststart)
        .with_range_us(start_us, end_us);
    remux_path_with_options(input_path, output_path, opts, Some(&token)).map_err(|e| e.to_string())
}

fn is_lossless_copy_eligible(
    plan: &ClipExportPlan,
    preset: &ExportPreset,
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
    container: ExportContainer,
) -> bool {
    if plan.source_start > 0.04
        || (plan.speed - 1.0).abs() > 1e-4
        || plan.muted
        || (plan.volume - 1.0).abs() > 1e-4
        || plan.fade_in > 1e-4
        || plan.fade_out > 1e-4
        || plan.brightness.abs() > 1e-4
        || (plan.contrast - 1.0).abs() > 1e-4
        || (plan.saturation - 1.0).abs() > 1e-4
        || (plan.gamma - 1.0).abs() > 1e-4
        || plan.temperature.abs() > 1e-4
        || plan.tint.abs() > 1e-4
        || plan.crop_left.abs() > 1e-4
        || plan.crop_right.abs() > 1e-4
        || plan.crop_top.abs() > 1e-4
        || plan.crop_bottom.abs() > 1e-4
        || target_w != src_w
        || target_h != src_h
        || preset.fps.is_some()
        || preset.loudness_norm != LoudnessNorm::Off
    {
        return false;
    }

    let Ok(session) = MediaSession::open_path_builtin(&plan.file_path) else {
        return false;
    };
    let streams = &session.media_info().streams;
    let has_compatible_video = streams
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .is_some_and(|s| match container {
            ExportContainer::Mp4 => s.codec.codec_id == CodecId::H264,
            ExportContainer::Mkv => matches!(s.codec.codec_id, CodecId::H264 | CodecId::Av1),
            ExportContainer::Webm => s.codec.codec_id == CodecId::Av1,
        });
    let has_compatible_audio = streams
        .iter()
        .filter(|s| s.media_type == MediaType::Audio)
        .all(|s| match container {
            ExportContainer::Mp4 => matches!(s.codec.codec_id, CodecId::Aac | CodecId::Mp3),
            ExportContainer::Mkv => matches!(
                s.codec.codec_id,
                CodecId::Aac | CodecId::Opus | CodecId::Flac | CodecId::Mp3 | CodecId::Vorbis
            ),
            ExportContainer::Webm => matches!(s.codec.codec_id, CodecId::Opus | CodecId::Vorbis),
        });
    has_compatible_video && has_compatible_audio
}

pub fn try_export_mp4_prism(
    project: &Project,
    preset: &ExportPreset,
    output_path: &str,
    range: Option<(f64, f64)>,
    cancel: &AtomicBool,
    tx: &Sender<ExportMessage>,
) -> Result<bool, String> {
    let lower_path = output_path.to_ascii_lowercase();
    if lower_path.ends_with(".wav") {
        return export_audio_only_prism(
            project,
            preset,
            output_path,
            range,
            cancel,
            tx,
            AudioOnlyFormat::Wav,
        );
    }
    if lower_path.ends_with(".opus") || lower_path.ends_with(".ogg") {
        return export_audio_only_prism(
            project,
            preset,
            output_path,
            range,
            cancel,
            tx,
            AudioOnlyFormat::OggOpus,
        );
    }
    if lower_path.ends_with(".flac") {
        return export_audio_only_prism(
            project,
            preset,
            output_path,
            range,
            cancel,
            tx,
            AudioOnlyFormat::Flac,
        );
    }
    let container = if lower_path.ends_with(".mp4") {
        ExportContainer::Mp4
    } else if lower_path.ends_with(".mkv") {
        ExportContainer::Mkv
    } else if lower_path.ends_with(".webm") {
        ExportContainer::Webm
    } else {
        return Ok(false);
    };
    let codec_ok = match container {
        ExportContainer::Mp4 | ExportContainer::Mkv => preset.video_codec == "libx264",
        ExportContainer::Webm => matches!(
            preset.video_codec.as_str(),
            "libaom-av1" | "av1" | "libsvtav1" | "libx264" | ""
        ),
    };
    if !codec_ok {
        return Ok(false);
    }

    let has_solo_audio = project.timeline.tracks.iter().any(|t| t.solo);
    let has_audio_tracks = project.timeline.tracks.iter().any(|t| {
        t.track_type == TrackType::Audio
            && !t.muted
            && (!has_solo_audio || t.solo)
            && !t.clips.is_empty()
    });

    let mut active_clips: Vec<&Clip> = project
        .timeline
        .tracks
        .iter()
        .filter(|t| t.track_type == TrackType::Video && t.visible && !t.muted)
        .flat_map(|t| t.clips.iter())
        .collect();

    if active_clips.is_empty() {
        return Ok(false);
    }

    active_clips.sort_by(|a, b| a.timeline_in.total_cmp(&b.timeline_in));

    let mut needs_compositing = false;
    for (idx, clip) in active_clips.iter().enumerate() {
        if !is_plain_clip(clip) {
            needs_compositing = true;
        }
        if idx > 0 && active_clips[idx - 1].timeline_out > clip.timeline_in + 1e-3 {
            needs_compositing = true;
        }
    }

    if needs_compositing {
        return export_composite_mp4_prism(
            project,
            preset,
            container,
            output_path,
            range,
            has_audio_tracks,
            cancel,
            tx,
        );
    }

    let mut plans: Vec<ClipExportPlan> = Vec::with_capacity(active_clips.len());
    for &clip in &active_clips {
        let Some(media_item) = project.media_pool.get(&clip.media_id) else {
            return Ok(false);
        };
        let clip_dur = (clip.timeline_out - clip.timeline_in).max(0.0);
        if clip_dur <= 1e-4 {
            continue;
        }
        let (tl_start, source_start, export_dur) = match range {
            Some((r_in, r_out)) => {
                let s_tl = clip.timeline_in.max(r_in);
                let e_tl = clip.timeline_out.min(r_out);
                if e_tl <= s_tl + 1e-4 {
                    continue;
                }
                (
                    s_tl,
                    clip.source_in + (s_tl - clip.timeline_in),
                    e_tl - s_tl,
                )
            }
            None => (clip.timeline_in, clip.source_in, clip_dur),
        };
        let spd = clip.speed.max(0.05);
        plans.push(ClipExportPlan {
            file_path: media_item.file_path.clone(),
            tl_start,
            source_start,
            source_end: source_start + export_dur * spd,
            clip_dur: export_dur,
            fade_in: clip.fade_in.max(0.0),
            fade_out: clip.fade_out.max(0.0),
            brightness: clip.brightness,
            contrast: clip.contrast,
            saturation: clip.saturation,
            gamma: clip.gamma,
            temperature: clip.temperature,
            tint: clip.tint,
            crop_left: clip.crop_left,
            crop_right: clip.crop_right,
            crop_top: clip.crop_top,
            crop_bottom: clip.crop_bottom,
            speed: spd,
            volume: clip.volume.max(0.0),
            muted: clip.muted,
        });
    }

    if plans.is_empty() {
        return Ok(false);
    }

    // Probe all clips upfront to confirm native container/codec support and consistent audio presence.
    let mut first_dims: Option<(u32, u32, u32, u32)> = None;
    let mut expected_has_audio: Option<bool> = None;
    for plan in &plans {
        let session = match MediaSession::open_path_builtin(&plan.file_path) {
            Ok(s) => s,
            Err(err) if err.is_unsupported() => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        let info = session.media_info();
        let Some(vs) = info
            .streams
            .iter()
            .find(|s| s.media_type == MediaType::Video)
        else {
            return Ok(false);
        };
        if !session.has_decoder(vs.id) {
            return Ok(false);
        }
        let Some(vp) = vs.codec.video.as_ref() else {
            return Ok(false);
        };
        if first_dims.is_none() {
            let (fn_n, fn_d) = vp
                .frame_rate
                .filter(|r| r.num > 0 && r.den > 0)
                .map(|r| (r.num, r.den))
                .unwrap_or((30, 1));
            first_dims = Some((vp.width, vp.height, fn_n, fn_d));
        }

        if !has_audio_tracks {
            let audio_stream = info
                .streams
                .iter()
                .find(|s| s.media_type == MediaType::Audio);
            if let Some(au) = audio_stream {
                if !session.has_decoder(au.id) {
                    return Ok(false);
                }
                if (plan.speed - 1.0).abs() >= 1e-4 && !plan.muted {
                    return Ok(false);
                }
            }
            let has_audio = audio_stream.is_some();
            match expected_has_audio {
                None => expected_has_audio = Some(has_audio),
                Some(prev) if prev != has_audio => return Ok(false),
                _ => {}
            }
        }
    }

    let use_audio_mixer = has_audio_tracks
        || (expected_has_audio == Some(true) && preset.loudness_norm != LoudnessNorm::Off);
    if use_audio_mixer {
        expected_has_audio = Some(true);
    }

    let Some((src_w, src_h, src_fps_num, src_fps_den)) = first_dims else {
        return Ok(false);
    };
    let target_w = (preset.width.unwrap_or(src_w) & !1).max(2);
    let target_h = (preset.height.unwrap_or(src_h) & !1).max(2);
    if target_w > 16_384 || target_h > 16_384 {
        return Err(format!(
            "Hedef video çözünürlüğü çok büyük: {}x{}",
            target_w, target_h
        ));
    }
    let (fps_num, fps_den) = if let Some(fps) = preset.fps.filter(|f| *f > 0.0) {
        ((fps.round() as u32).max(1), 1)
    } else {
        (src_fps_num, src_fps_den)
    };

    if plans.len() == 1
        && !use_audio_mixer
        && is_lossless_copy_eligible(
            &plans[0], preset, src_w, src_h, target_w, target_h, container,
        )
    {
        let end_us = Some((plans[0].source_end.max(0.0) * 1_000_000.0).round() as i64);
        if try_lossless_remux_prism(
            &plans[0].file_path,
            output_path,
            RemuxContainer::from(container),
            None,
            end_us,
            container == ExportContainer::Mp4,
            cancel,
        )
        .is_ok()
        {
            log::info!(
                "prisM. Engine: lossless stream-copy remux completed -> {}",
                output_path
            );
            let _ = tx.send(ExportMessage::Progress(100.0));
            return Ok(true);
        }
    }

    let video_tb = TimeBase::new(fps_den, fps_num).map_err(|e| e.to_string())?;
    let audio_tb = TimeBase::new(1, 48_000).map_err(|e| e.to_string())?;
    let mut cfg = ExportConfig::new(target_w, target_h, fps_num, fps_den)
        .with_prefer_hardware(cfg!(all(feature = "vaapi", target_os = "linux")));
    cfg.container = container;
    if expected_has_audio != Some(true) {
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

    let export_tl_start = plans[0].tl_start;
    let export_tl_end = plans
        .iter()
        .map(|p| p.tl_start + (p.source_end - p.source_start))
        .fold(export_tl_start, f64::max);
    let total_export_dur = (export_tl_end - export_tl_start).max(1e-4);

    let mut last_video_pts: Option<i64> = None;
    let mut last_audio_pts: Option<i64> = None;

    for plan in &plans {
        let mut session =
            MediaSession::open_path_builtin(&plan.file_path).map_err(|e| e.to_string())?;
        let info = session.media_info().clone();
        let Some(video_stream) = info
            .streams
            .iter()
            .find(|s| s.media_type == MediaType::Video)
            .cloned()
        else {
            drop(exporter);
            let _ = std::fs::remove_file(out_path);
            return Ok(false);
        };
        let audio_id = info
            .streams
            .iter()
            .find(|s| s.media_type == MediaType::Audio)
            .map(|s| s.id);

        if plan.source_start > 0.05 {
            let target_us = (plan.source_start * 1_000_000.0).round() as i64;
            let seek_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
                .rescale_to(video_stream.time_base)
                .unwrap_or_else(|| Timestamp::new(0, video_stream.time_base));
            if session.seek_keyframe(video_stream.id, seek_ts).is_err() {
                drop(exporter);
                let _ = std::fs::remove_file(out_path);
                return Ok(false);
            }
        }

        let clip_tl_offset = plan.tl_start - export_tl_start;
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
                    if pts_secs < plan.source_start - 0.001 {
                        continue;
                    }
                    if pts_secs > plan.source_end {
                        break;
                    }
                    if vf.format != PixelFormat::Yuv420p {
                        drop(exporter);
                        let _ = std::fs::remove_file(out_path);
                        return Ok(false);
                    }

                    let rel_clip_secs = ((pts_secs - plan.source_start) / plan.speed).max(0.0);
                    let fade_factor = compute_fade_factor(
                        rel_clip_secs,
                        plan.clip_dur,
                        plan.fade_in,
                        plan.fade_out,
                    );
                    let mut vf = crop_yuv420p_frame(
                        vf,
                        plan.crop_left,
                        plan.crop_right,
                        plan.crop_top,
                        plan.crop_bottom,
                    )?;
                    apply_video_fade_and_color(
                        &mut vf,
                        fade_factor,
                        plan.brightness,
                        plan.contrast,
                        plan.saturation,
                        plan.gamma,
                        plan.temperature,
                        plan.tint,
                    );

                    let tl_pts_secs = (clip_tl_offset + rel_clip_secs).max(0.0);
                    let mut v_pts =
                        (tl_pts_secs * f64::from(fps_num) / f64::from(fps_den)).round() as i64;
                    if let Some(prev) = last_video_pts {
                        if v_pts <= prev {
                            v_pts = prev + 1;
                        }
                    }
                    last_video_pts = Some(v_pts);
                    vf.info.pts = Some(v_pts);
                    vf.info.time_base = video_tb;
                    vf.info.duration = Some(1);

                    if vf.width == target_w && vf.height == target_h {
                        exporter
                            .push_video(&vf, Some(&token))
                            .map_err(|e| e.to_string())?;
                    } else {
                        let mut scaled = scale_video_frame_pooled(
                            &vf,
                            target_w,
                            target_h,
                            ScaleAlgorithm::Lanczos3,
                            pool,
                        )
                        .map_err(|e| e.to_string())?;
                        scaled.info = vf.info;
                        let res = exporter.push_video(&scaled, Some(&token));
                        pool.release(scaled);
                        res.map_err(|e| e.to_string())?;
                    }
                    pushed_any = true;
                    let pct = ((tl_pts_secs / total_export_dur) * 100.0).clamp(0.0, 99.0) as f32;
                    let _ = tx.send(ExportMessage::Progress(pct));
                }
                Ok((sid, DecodedFrame::Audio(af))) if !use_audio_mixer && audio_id == Some(sid) => {
                    let pts_secs = af
                        .info
                        .pts
                        .and_then(|p| {
                            Timestamp::new(p, af.info.time_base)
                                .rescale_to(TimeBase::MICROSECONDS)
                                .map(|t| t.value as f64 / 1_000_000.0)
                        })
                        .unwrap_or(0.0);
                    if pts_secs < plan.source_start - 0.001 {
                        continue;
                    }
                    if pts_secs > plan.source_end {
                        continue;
                    }
                    let rel_clip_secs = ((pts_secs - plan.source_start) / plan.speed).max(0.0);
                    let fade_factor = compute_fade_factor(
                        rel_clip_secs,
                        plan.clip_dur,
                        plan.fade_in,
                        plan.fade_out,
                    );
                    let audio_gain = if plan.muted {
                        0.0
                    } else {
                        plan.volume * fade_factor
                    };
                    let mut af = apply_audio_gain(af, audio_gain)?;

                    let tl_pts_secs = (clip_tl_offset + rel_clip_secs).max(0.0);
                    let mut a_pts = (tl_pts_secs * 48_000.0).round() as i64;
                    if let Some(prev) = last_audio_pts {
                        if a_pts <= prev {
                            a_pts = prev + 1024;
                        }
                    }
                    last_audio_pts = Some(a_pts);
                    af.info.pts = Some(a_pts);
                    af.info.time_base = audio_tb;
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
    }

    if use_audio_mixer {
        let loudness_gain = compute_loudness_gain(
            project,
            export_tl_start,
            export_tl_end,
            preset.loudness_norm,
        );
        push_audio_mixer_to_sink(
            project,
            export_tl_start,
            export_tl_end,
            audio_tb,
            loudness_gain,
            cancel,
            &token,
            out_path,
            |af, tok| exporter.push_audio(af, tok).map_err(|e| e.to_string()),
        )?;
    }

    if let Err(e) = exporter.finish(Some(&token)) {
        let _ = std::fs::remove_file(out_path);
        return Err(e.to_string());
    }
    let _ = tx.send(ExportMessage::Progress(100.0));
    log::info!(
        "prisM. Engine: exported {} ({} clip(s))",
        output_path,
        plans.len()
    );
    Ok(true)
}

fn compute_loudness_gain(project: &Project, tl_start: f64, tl_end: f64, norm: LoudnessNorm) -> f32 {
    let Some(target_lufs) = norm.target_lufs() else {
        return 1.0;
    };
    let mut mixer = trim_media::audio::AudioMixer::new();
    let mut meter = EbuR128Meter::new(48_000, 2);
    let mut cursor_t = tl_start;
    while cursor_t < tl_end - 1e-4 {
        let win_end = (cursor_t + 1.0).min(tl_end);
        let mixed = mixer.mix_timeline_chunk(project, cursor_t, win_end);
        meter.push_stereo_f32(mixed);
        cursor_t = win_end;
    }
    meter
        .finalize()
        .linear_gain_for_target(f64::from(target_lufs), 24.0)
}

#[allow(clippy::too_many_arguments)]
fn push_audio_mixer_to_sink<F>(
    project: &Project,
    tl_start: f64,
    tl_end: f64,
    audio_tb: TimeBase,
    loudness_gain: f32,
    cancel: &AtomicBool,
    token: &CancellationToken,
    out_path: &Path,
    mut push_audio: F,
) -> Result<(), String>
where
    F: FnMut(&AudioFrame, Option<&CancellationToken>) -> Result<(), String>,
{
    let mut mixer = trim_media::audio::AudioMixer::new();
    let mut cursor_t = tl_start;
    let mut pts_samples: i64 = 0;
    let apply_norm = (loudness_gain - 1.0).abs() > 1e-4;
    let mut limiter = SoftLimiter::new(48_000, -0.1, 60.0);
    while cursor_t < tl_end - 1e-4 {
        if cancel.load(Ordering::SeqCst) {
            token.cancel();
            let _ = std::fs::remove_file(out_path);
            return Err("Dışa aktarma iptal edildi.".to_string());
        }
        let win_end = (cursor_t + 1.0).min(tl_end);
        let mixed = mixer.mix_timeline_chunk(project, cursor_t, win_end);
        let n_frames = mixed.len();
        let mut offset = 0usize;
        while offset < n_frames {
            let n = (n_frames - offset).min(1024);
            let mut info = FrameInfo::new(audio_tb);
            info.pts = Some(pts_samples);
            let mut af = AudioFrame::allocate(
                48_000,
                ChannelLayout::Stereo,
                SampleFormat::F32,
                SampleLayout::Planar,
                n,
                info,
            )
            .map_err(|e| e.to_string())?;
            let planes = af.buffer.planes_mut();
            if planes.len() >= 2 {
                for i in 0..n {
                    let [mut l, mut r] = mixed[offset + i];
                    if apply_norm {
                        [l, r] = limiter.process_stereo(l * loudness_gain, r * loudness_gain);
                    }
                    planes[0][i * 4..i * 4 + 4].copy_from_slice(&l.to_le_bytes());
                    planes[1][i * 4..i * 4 + 4].copy_from_slice(&r.to_le_bytes());
                }
            }
            push_audio(&af, Some(token))?;
            pts_samples += n as i64;
            offset += n;
        }
        cursor_t = win_end;
    }
    Ok(())
}

fn rgba_image_to_yuv420p(
    img: &image::RgbaImage,
    info: FrameInfo,
) -> Result<media_video::VideoFrame, String> {
    let w = (img.width() & !1).max(2);
    let h = (img.height() & !1).max(2);
    let mut vf = media_video::VideoFrame::allocate(w, h, PixelFormat::Yuv420p, info)
        .map_err(|e| e.to_string())?;
    let raw = img.as_raw();
    let src_w = img.width() as usize;
    let (y_stride, u_stride, v_stride) = {
        let planes = vf.buffer.planes();
        (planes[0].stride(), planes[1].stride(), planes[2].stride())
    };
    let planes = vf.buffer.planes_mut();
    let (y_plane, rest) = planes.split_at_mut(1);
    let (u_plane, v_plane) = rest.split_at_mut(1);
    let yd = y_plane[0].data_mut();
    let ud = u_plane[0].data_mut();
    let vd = v_plane[0].data_mut();

    for row in 0..(h as usize) {
        let y_row_off = row * y_stride;
        let src_row_off = row * src_w * 4;
        for col in 0..(w as usize) {
            let p = src_row_off + col * 4;
            let r = raw[p] as f32;
            let g = raw[p + 1] as f32;
            let b = raw[p + 2] as f32;
            let y = (0.299 * r + 0.587 * g + 0.114 * b)
                .round()
                .clamp(0.0, 255.0) as u8;
            yd[y_row_off + col] = y;
        }
    }

    for row in (0..(h as usize)).step_by(2) {
        let uv_row = row / 2;
        let u_row_off = uv_row * u_stride;
        let v_row_off = uv_row * v_stride;
        for col in (0..(w as usize)).step_by(2) {
            let mut r_sum = 0.0_f32;
            let mut g_sum = 0.0_f32;
            let mut b_sum = 0.0_f32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let p = ((row + dy) * src_w + (col + dx)) * 4;
                    r_sum += raw[p] as f32;
                    g_sum += raw[p + 1] as f32;
                    b_sum += raw[p + 2] as f32;
                }
            }
            let r = r_sum * 0.25;
            let g = g_sum * 0.25;
            let b = b_sum * 0.25;
            let u = (-0.168736 * r - 0.331264 * g + 0.5 * b + 128.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            let v = (0.5 * r - 0.418688 * g - 0.081312 * b + 128.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            ud[u_row_off + col / 2] = u;
            vd[v_row_off + col / 2] = v;
        }
    }

    Ok(vf)
}

#[allow(clippy::too_many_arguments)]
fn export_composite_mp4_prism(
    project: &Project,
    preset: &ExportPreset,
    container: ExportContainer,
    output_path: &str,
    range: Option<(f64, f64)>,
    has_audio_tracks: bool,
    cancel: &AtomicBool,
    tx: &Sender<ExportMessage>,
) -> Result<bool, String> {
    // Verify all referenced video items are supported natively by prisM-Engine before starting.
    for media_item in project.media_pool.values() {
        if media_item.media_type != trim_core::media::MediaType::Video {
            continue;
        }
        let session = match MediaSession::open_path_builtin(&media_item.file_path) {
            Ok(s) => s,
            Err(err) if err.is_unsupported() => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        let Some(vs) = session
            .media_info()
            .streams
            .iter()
            .find(|s| s.media_type == MediaType::Video)
        else {
            return Ok(false);
        };
        if !session.has_decoder(vs.id) {
            return Ok(false);
        }
    }

    let (tl_start, tl_end) = match range {
        Some((s, e)) if e > s + 1e-4 => (s, e),
        _ => (0.0, project.timeline.duration()),
    };
    let total_dur = (tl_end - tl_start).max(1e-4);
    let target_w = (preset.width.unwrap_or(project.timeline.width) & !1).max(2);
    let target_h = (preset.height.unwrap_or(project.timeline.height) & !1).max(2);
    if target_w > 16_384 || target_h > 16_384 {
        return Err(format!(
            "Hedef video çözünürlüğü çok büyük: {}x{}",
            target_w, target_h
        ));
    }
    let fps = preset.fps.unwrap_or(project.timeline.fps).max(1.0);
    let fps_num = (fps.round() as u32).max(1);
    let fps_den = 1u32;

    let video_tb = TimeBase::new(fps_den, fps_num).map_err(|e| e.to_string())?;
    let audio_tb = TimeBase::new(1, 48_000).map_err(|e| e.to_string())?;
    let mut cfg = ExportConfig::new(target_w, target_h, fps_num, fps_den)
        .with_prefer_hardware(cfg!(all(feature = "vaapi", target_os = "linux")));
    cfg.container = container;
    let has_any_audio = has_audio_tracks
        || project
            .media_pool
            .values()
            .any(|m| m.has_audio() || m.media_type == trim_core::media::MediaType::Video);
    if !has_any_audio {
        cfg.audio = None;
    }

    let out_path = Path::new(output_path);
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let _ = tx.send(ExportMessage::Status(
        "prisM. Engine (Çok Katmanlı Kompozisyon) ile dışa aktarılıyor...".to_string(),
    ));

    let mut exporter = ExportSession::create(out_path, cfg).map_err(|e| e.to_string())?;
    let token = CancellationToken::new();
    let mut video_engine = trim_media::video::VideoEngine::new();
    let total_frames = ((total_dur * f64::from(fps_num) / f64::from(fps_den)).ceil() as i64).max(1);

    // Optional per-clip online video stabilizer (pure-Rust deshake) when any clip requests it.
    let mut stabilizers: std::collections::HashMap<String, VideoStabilizer> =
        std::collections::HashMap::new();
    let mut stab_scratch: Vec<u8> = Vec::new();
    for track in &project.timeline.tracks {
        if track.track_type == TrackType::Video && track.visible && !track.muted {
            for clip in &track.clips {
                if clip.stabilization_strength > 0.001 {
                    stabilizers.insert(
                        clip.id.clone(),
                        VideoStabilizer::new(clip.stabilization_strength),
                    );
                }
            }
        }
    }

    for f_idx in 0..total_frames {
        if cancel.load(Ordering::SeqCst) {
            token.cancel();
            drop(exporter);
            let _ = std::fs::remove_file(out_path);
            return Err("Dışa aktarma iptal edildi.".to_string());
        }
        let t = tl_start + (f_idx as f64) * f64::from(fps_den) / f64::from(fps_num);
        let mut rgba = match video_engine.render_timeline_frame(project, t, false) {
            Some(frame) => {
                if frame.width() == target_w && frame.height() == target_h {
                    (*frame).clone()
                } else {
                    image::imageops::resize(
                        &*frame,
                        target_w,
                        target_h,
                        image::imageops::FilterType::Triangle,
                    )
                }
            }
            None => image::RgbaImage::from_pixel(target_w, target_h, image::Rgba([0, 0, 0, 255])),
        };
        if !stabilizers.is_empty() {
            let active_stab_clip = project
                .timeline
                .tracks
                .iter()
                .rev()
                .filter(|tr| tr.track_type == TrackType::Video && tr.visible && !tr.muted)
                .flat_map(|tr| tr.clips.iter())
                .find(|c| {
                    c.stabilization_strength > 0.001 && t >= c.timeline_in && t <= c.timeline_out
                })
                .map(|c| c.id.as_str());
            if let Some(clip_id) = active_stab_clip {
                if let Some(stab) = stabilizers.get_mut(clip_id) {
                    let src_bytes = rgba.as_raw();
                    if stab_scratch.len() != src_bytes.len() {
                        stab_scratch.resize(src_bytes.len(), 0);
                    }
                    stab.stabilize_rgba8_slice(src_bytes, target_w, target_h, &mut stab_scratch)
                        .map_err(|e| e.to_string())?;
                    rgba.as_mut().copy_from_slice(&stab_scratch);
                }
            }
        }
        let mut info = FrameInfo::new(video_tb);
        info.pts = Some(f_idx);
        info.duration = Some(1);
        let vf = rgba_image_to_yuv420p(&rgba, info)?;
        exporter
            .push_video(&vf, Some(&token))
            .map_err(|e| e.to_string())?;
        let pct = ((f_idx as f32 / total_frames as f32) * 90.0).clamp(0.0, 90.0);
        let _ = tx.send(ExportMessage::Progress(pct));
    }

    if has_any_audio {
        let loudness_gain = compute_loudness_gain(project, tl_start, tl_end, preset.loudness_norm);
        push_audio_mixer_to_sink(
            project,
            tl_start,
            tl_end,
            audio_tb,
            loudness_gain,
            cancel,
            &token,
            out_path,
            |af, tok| exporter.push_audio(af, tok).map_err(|e| e.to_string()),
        )?;
    }

    if let Err(e) = exporter.finish(Some(&token)) {
        let _ = std::fs::remove_file(out_path);
        return Err(e.to_string());
    }
    let _ = tx.send(ExportMessage::Progress(100.0));
    log::info!(
        "prisM. Engine (composite): exported {} ({} frame(s))",
        output_path,
        total_frames
    );
    Ok(true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioOnlyFormat {
    Wav,
    OggOpus,
    Flac,
}

fn export_audio_only_prism(
    project: &Project,
    preset: &ExportPreset,
    output_path: &str,
    range: Option<(f64, f64)>,
    cancel: &AtomicBool,
    tx: &Sender<ExportMessage>,
    format: AudioOnlyFormat,
) -> Result<bool, String> {
    let (tl_start, tl_end) = if let Some((s, e)) = range {
        (s.max(0.0), e.max(s + 1e-3))
    } else {
        let mut max_end = 0.0_f64;
        for track in &project.timeline.tracks {
            for clip in &track.clips {
                max_end = max_end.max(clip.timeline_out);
            }
        }
        (0.0, max_end)
    };
    if tl_end <= tl_start + 1e-4 {
        return Ok(false);
    }

    // Verify all referenced media files can be opened natively by prisM. Engine.
    for item in project.media_pool.values() {
        if MediaSession::open_path_builtin(&item.file_path).is_err() {
            return Ok(false);
        }
    }

    let out_path = Path::new(output_path);
    let audio_tb = TimeBase::new(1, 48_000).map_err(|e| e.to_string())?;
    let token = CancellationToken::new();
    let loudness_gain = compute_loudness_gain(project, tl_start, tl_end, preset.loudness_norm);
    match format {
        AudioOnlyFormat::OggOpus => {
            let mut opus =
                OggOpusExportSession::create(out_path, 2, 128_000).map_err(|e| e.to_string())?;
            push_audio_mixer_to_sink(
                project,
                tl_start,
                tl_end,
                audio_tb,
                loudness_gain,
                cancel,
                &token,
                out_path,
                |af, tok| opus.push_audio(af, tok).map_err(|e| e.to_string()),
            )?;
            opus.finish(Some(&token)).map_err(|e| e.to_string())?;
            log::info!("prisM. Engine: exported Ogg/Opus {}", output_path);
        }
        AudioOnlyFormat::Flac => {
            let mut flac =
                FlacExportSession::create(out_path, 48_000, 2).map_err(|e| e.to_string())?;
            push_audio_mixer_to_sink(
                project,
                tl_start,
                tl_end,
                audio_tb,
                loudness_gain,
                cancel,
                &token,
                out_path,
                |af, tok| flac.push_audio(af, tok).map_err(|e| e.to_string()),
            )?;
            flac.finish(Some(&token)).map_err(|e| e.to_string())?;
            log::info!("prisM. Engine: exported FLAC {}", output_path);
        }
        AudioOnlyFormat::Wav => {
            let mut wav =
                WavExportSession::create(out_path, 48_000, 2).map_err(|e| e.to_string())?;
            push_audio_mixer_to_sink(
                project,
                tl_start,
                tl_end,
                audio_tb,
                loudness_gain,
                cancel,
                &token,
                out_path,
                |af, tok| wav.push_audio(af, tok).map_err(|e| e.to_string()),
            )?;
            wav.finish(Some(&token)).map_err(|e| e.to_string())?;
            log::info!("prisM. Engine: exported WAV {}", output_path);
        }
    }
    let _ = tx.send(ExportMessage::Progress(100.0));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::channel;

    use media_core::{FrameInfo, TimeBase};
    use media_engine::{ExportConfig, ExportSession, MediaSession};
    use media_video::{PixelFormat, VideoFrame};
    use trim_core::clip::Clip;
    use trim_core::media::{MediaItem, MediaType};
    use trim_core::project::Project;
    use trim_core::track::{Track, TrackType};

    use super::try_export_mp4_prism;
    use crate::presets::{ExportPreset, LoudnessNorm};

    fn write_synthetic_mp4(path: &std::path::Path, frames: i64) {
        let mut cfg = ExportConfig::new(32, 32, 30, 1);
        cfg.video.qp = 0;
        cfg.audio = None;
        let mut session = ExportSession::create(path, cfg).expect("create");
        let tb = TimeBase::new(1, 30).expect("tb");
        for i in 0..frames {
            let mut info = FrameInfo::new(tb);
            info.pts = Some(i);
            info.duration = Some(1);
            let vf = VideoFrame::allocate(32, 32, PixelFormat::Yuv420p, info).expect("vf");
            session.push_video(&vf, None).expect("push");
        }
        session.finish(None).expect("finish");
    }

    #[test]
    fn prism_export_concatenates_two_native_mp4_clips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clip_a_path = dir.path().join("a.mp4");
        let clip_b_path = dir.path().join("b.mp4");
        let out_path = dir.path().join("out.mp4");
        write_synthetic_mp4(&clip_a_path, 3);
        write_synthetic_mp4(&clip_b_path, 3);

        let mut media_a = MediaItem::new(clip_a_path.to_str().unwrap());
        media_a.id = "m_a".to_string();
        media_a.media_type = MediaType::Video;
        media_a.width = 32;
        media_a.height = 32;
        media_a.fps = 30.0;
        media_a.duration = 0.1;

        let mut media_b = MediaItem::new(clip_b_path.to_str().unwrap());
        media_b.id = "m_b".to_string();
        media_b.media_type = MediaType::Video;
        media_b.width = 32;
        media_b.height = 32;
        media_b.fps = 30.0;
        media_b.duration = 0.1;

        let mut track = Track::new("V1", TrackType::Video);
        let mut c1 = Clip::new("m_a", 0.0, 0.1);
        c1.source_in = 0.0;
        let mut c2 = Clip::new("m_b", 0.1, 0.2);
        c2.source_in = 0.0;
        c2.fade_out = 0.05;
        c2.brightness = 0.1;
        c2.saturation = 1.15;
        c2.gamma = 1.05;
        c2.volume = 0.8;
        track.clips.push(c1);
        track.clips.push(c2);

        let mut project = Project::default();
        project.media_pool.insert("m_a".to_string(), media_a);
        project.media_pool.insert("m_b".to_string(), media_b);
        project.timeline.tracks.push(track);

        let preset = ExportPreset {
            width: Some(32),
            height: Some(32),
            fps: Some(30.0),
            loudness_norm: LoudnessNorm::Off,
            ..Default::default()
        };

        let cancel = AtomicBool::new(false);
        let (tx, _rx) = channel();
        let handled = try_export_mp4_prism(
            &project,
            &preset,
            out_path.to_str().unwrap(),
            None,
            &cancel,
            &tx,
        )
        .expect("export");
        assert!(handled, "two plain MP4 clips should export natively");
        assert!(out_path.is_file());

        let probed = MediaSession::open_path_builtin(&out_path).expect("probe exported mp4");
        assert!(!probed.media_info().streams.is_empty());
    }

    #[test]
    fn prism_export_with_separate_audio_track_via_audio_mixer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vid_path = dir.path().join("v1.mp4");
        let wav_path = dir.path().join("a1.wav");
        let out_path = dir.path().join("out_av.mp4");
        write_synthetic_mp4(&vid_path, 15);

        // Write a minimal 0.5s 48kHz stereo PCM16 WAV file
        let num_samples: u32 = 24_000;
        let data_bytes = num_samples * 4;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // Stereo
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_samples {
            let s = ((i as f32 * 0.05).sin() * 8000.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&wav_path, &wav).expect("write wav");

        let mut project = Project::default();
        project.timeline.tracks.clear();

        let mut mv = MediaItem::new(&vid_path);
        mv.id = "mv".to_string();
        mv.media_type = MediaType::Video;
        mv.duration = 0.5;
        project.media_pool.insert("mv".to_string(), mv);

        let mut ma = MediaItem::new(&wav_path);
        ma.id = "ma".to_string();
        ma.media_type = MediaType::Audio;
        ma.duration = 0.5;
        project.media_pool.insert("ma".to_string(), ma);

        let mut v_track = Track::new("V1", TrackType::Video);
        let mut vc = Clip::new("mv", 0.0, 0.5);
        vc.source_in = 0.0;
        vc.source_out = Some(0.5);
        v_track.add_clip(vc);

        let mut a_track = Track::new("A1", TrackType::Audio);
        let mut ac = Clip::new("ma", 0.0, 0.5);
        ac.source_in = 0.0;
        ac.source_out = Some(0.5);
        a_track.add_clip(ac);

        project.timeline.tracks.push(v_track);
        project.timeline.tracks.push(a_track);

        let preset = ExportPreset {
            width: Some(32),
            height: Some(32),
            fps: Some(30.0),
            loudness_norm: LoudnessNorm::Off,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let (tx, _rx) = channel();
        let handled = try_export_mp4_prism(
            &project,
            &preset,
            out_path.to_str().unwrap(),
            None,
            &cancel,
            &tx,
        )
        .expect("export");
        assert!(
            handled,
            "video + separate Audio track should export natively"
        );
        let sess = MediaSession::open_path_builtin(&out_path).expect("open exported mp4");
        let streams = &sess.media_info().streams;
        assert!(streams
            .iter()
            .any(|s| s.media_type == media_core::MediaType::Video));
        assert!(streams
            .iter()
            .any(|s| s.media_type == media_core::MediaType::Audio));
    }

    #[test]
    fn prism_export_overlapping_layers_and_transition_natively() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vid_a = dir.path().join("layer_a.mp4");
        let vid_b = dir.path().join("layer_b.mp4");
        let out_path = dir.path().join("out_composite.mp4");
        write_synthetic_mp4(&vid_a, 15);
        write_synthetic_mp4(&vid_b, 15);

        let mut project = Project::default();
        project.timeline.tracks.clear();

        let mut ma = MediaItem::new(&vid_a);
        ma.id = "ma".to_string();
        ma.media_type = MediaType::Video;
        ma.duration = 0.5;
        project.media_pool.insert("ma".to_string(), ma);

        let mut mb = MediaItem::new(&vid_b);
        mb.id = "mb".to_string();
        mb.media_type = MediaType::Video;
        mb.duration = 0.5;
        project.media_pool.insert("mb".to_string(), mb);

        let mut v1 = Track::new("V1", TrackType::Video);
        let mut c1 = Clip::new("ma", 0.0, 0.5);
        c1.source_in = 0.0;
        c1.source_out = Some(0.5);
        c1.transition_in = Some("cross_dissolve".to_string());
        c1.fade_in = 0.2;
        v1.add_clip(c1);

        let mut v2 = Track::new("V2", TrackType::Video);
        let mut c2 = Clip::new("mb", 0.1, 0.4);
        c2.source_in = 0.0;
        c2.source_out = Some(0.3);
        c2.opacity = 0.6;
        v2.add_clip(c2);

        project.timeline.tracks.push(v2);
        project.timeline.tracks.push(v1);

        let preset = ExportPreset {
            width: Some(32),
            height: Some(32),
            fps: Some(30.0),
            loudness_norm: LoudnessNorm::Off,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let (tx, _rx) = channel();
        let handled = try_export_mp4_prism(
            &project,
            &preset,
            out_path.to_str().unwrap(),
            None,
            &cancel,
            &tx,
        )
        .expect("composite export");
        assert!(
            handled,
            "overlapping layers + transition should export natively"
        );
        let sess = MediaSession::open_path_builtin(&out_path).expect("open composite mp4");
        assert!(sess
            .media_info()
            .streams
            .iter()
            .any(|s| s.media_type == media_core::MediaType::Video));
    }

    #[test]
    fn prism_export_loudness_norm_youtube_natively() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vid_path = dir.path().join("v_norm.mp4");
        let wav_path = dir.path().join("a_norm.wav");
        let out_path = dir.path().join("out_norm.mp4");
        write_synthetic_mp4(&vid_path, 15);

        let num_samples: u32 = 24_000;
        let data_bytes = num_samples * 4;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_samples {
            let s = ((i as f32 * 0.05).sin() * 1500.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&wav_path, &wav).expect("write wav");

        let mut project = Project::default();
        project.timeline.tracks.clear();
        let mut mv = MediaItem::new(&vid_path);
        mv.id = "mv".to_string();
        mv.media_type = MediaType::Video;
        mv.duration = 0.5;
        project.media_pool.insert("mv".to_string(), mv);

        let mut ma = MediaItem::new(&wav_path);
        ma.id = "ma".to_string();
        ma.media_type = MediaType::Audio;
        ma.duration = 0.5;
        project.media_pool.insert("ma".to_string(), ma);

        let mut v_track = Track::new("V1", TrackType::Video);
        let mut vc = Clip::new("mv", 0.0, 0.5);
        vc.source_in = 0.0;
        vc.source_out = Some(0.5);
        v_track.add_clip(vc);

        let mut a_track = Track::new("A1", TrackType::Audio);
        let mut ac = Clip::new("ma", 0.0, 0.5);
        ac.source_in = 0.0;
        ac.source_out = Some(0.5);
        a_track.add_clip(ac);

        project.timeline.tracks.push(v_track);
        project.timeline.tracks.push(a_track);

        let preset = ExportPreset {
            width: Some(32),
            height: Some(32),
            fps: Some(30.0),
            loudness_norm: LoudnessNorm::YouTube,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let (tx, _rx) = channel();
        let handled = try_export_mp4_prism(
            &project,
            &preset,
            out_path.to_str().unwrap(),
            None,
            &cancel,
            &tx,
        )
        .expect("norm export");
        assert!(handled, "YouTube LoudnessNorm MP4 should export natively");
        assert!(out_path.is_file());
    }

    #[test]
    fn prism_exports_mkv_and_wav_natively() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.mp4");
        let mkv_out = dir.path().join("out.mkv");
        let wav_out = dir.path().join("out.wav");
        write_synthetic_mp4(&src_path, 6);

        let mut project = Project::new("MkvWavTest");
        project.timeline.tracks.clear();
        let mut media = MediaItem::new(&src_path);
        media.id = "m1".to_string();
        media.media_type = MediaType::Video;
        media.duration = 0.2;
        media.width = 32;
        media.height = 32;
        media.fps = 30.0;
        project.media_pool.insert("m1".to_string(), media);

        let mut v_track = Track::new("V1", TrackType::Video);
        let mut vc = Clip::new("m1", 0.0, 0.2);
        vc.source_in = 0.0;
        vc.source_out = Some(0.2);
        v_track.add_clip(vc);
        project.timeline.tracks.push(v_track);

        let preset = ExportPreset {
            width: Some(32),
            height: Some(32),
            fps: Some(30.0),
            loudness_norm: LoudnessNorm::Off,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let (tx, _rx) = channel();

        assert!(try_export_mp4_prism(
            &project,
            &preset,
            mkv_out.to_str().unwrap(),
            None,
            &cancel,
            &tx
        )
        .expect("mkv export"));
        let mkv_session = MediaSession::open_path_builtin(&mkv_out).expect("open exported mkv");
        assert!(!mkv_session.media_info().streams.is_empty());

        assert!(try_export_mp4_prism(
            &project,
            &preset,
            wav_out.to_str().unwrap(),
            None,
            &cancel,
            &tx
        )
        .expect("wav export"));
        let wav_session = MediaSession::open_path_builtin(&wav_out).expect("open exported wav");
        assert_eq!(
            wav_session.media_info().streams[0].codec.codec_id,
            media_core::CodecId::Pcm
        );

        let opus_out = dir.path().join("out.opus");
        assert!(try_export_mp4_prism(
            &project,
            &preset,
            opus_out.to_str().unwrap(),
            None,
            &cancel,
            &tx
        )
        .expect("opus export"));
        let opus_session = MediaSession::open_path_builtin(&opus_out).expect("open exported opus");
        assert_eq!(opus_session.media_info().format_name, "ogg");
        assert_eq!(
            opus_session.media_info().streams[0].codec.codec_id,
            media_core::CodecId::Opus
        );
    }

    #[test]
    fn prism_export_writes_native_webm_av1() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_path = dir.path().join("src.mp4");
        let webm_out = dir.path().join("out.webm");
        write_synthetic_mp4(&src_path, 4);

        let mut media = MediaItem::new(src_path.to_str().unwrap());
        media.id = "m_webm".to_string();
        media.media_type = MediaType::Video;
        media.width = 32;
        media.height = 32;
        media.fps = 30.0;
        media.duration = 0.133;

        let mut track = Track::new("V1", TrackType::Video);
        let mut clip = Clip::new("m_webm", 0.0, 0.133);
        clip.source_in = 0.0;
        track.clips.push(clip);

        let mut project = Project::default();
        project.media_pool.insert("m_webm".to_string(), media);
        project.timeline.tracks.push(track);

        let preset = ExportPreset {
            video_codec: "libaom-av1".into(),
            audio_codec: "libopus".into(),
            width: Some(32),
            height: Some(32),
            fps: Some(30.0),
            loudness_norm: LoudnessNorm::Off,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let (tx, _rx) = channel();

        assert!(try_export_mp4_prism(
            &project,
            &preset,
            webm_out.to_str().unwrap(),
            None,
            &cancel,
            &tx
        )
        .expect("webm export"));

        let webm_session = MediaSession::open_path_builtin(&webm_out).expect("open exported webm");
        assert_eq!(webm_session.media_info().format_name, "webm");
        assert!(webm_session
            .media_info()
            .streams
            .iter()
            .any(|s| s.codec.codec_id == media_core::CodecId::Av1));
    }
}
