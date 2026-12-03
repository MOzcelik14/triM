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

use media_audio::{convert_audio_frame, AudioFrame, SampleFormat, SampleLayout};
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
        && clip.speed > 0.05
        && clip.transition_in.is_none()
        && clip.transition_out.is_none()
        && clip.custom_lut_path.is_none()
        && clip.text_overlay.is_none()
        && clip.keyframes.is_empty()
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
            let s_off = (sy + r) * s_stride + sx;
            let d_off = r * d_stride;
            d_data[d_off..d_off + row_w].copy_from_slice(&s_data[s_off..s_off + row_w]);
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
        for chunk in plane.chunks_exact_mut(4) {
            let s = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) * g;
            chunk.copy_from_slice(&s.to_le_bytes());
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

    let mut active_clips: Vec<(&trim_core::track::Track, &Clip)> = project
        .timeline
        .tracks
        .iter()
        .filter(|t| t.visible && !t.muted)
        .flat_map(|t| t.clips.iter().map(move |c| (t, c)))
        .collect();

    if active_clips.is_empty() {
        return Ok(false);
    }

    active_clips.sort_by(|a, b| a.1.timeline_in.total_cmp(&b.1.timeline_in));

    for (idx, (track, clip)) in active_clips.iter().enumerate() {
        if track.track_type != TrackType::Video || !is_plain_clip(clip) {
            return Ok(false);
        }
        if idx > 0 && active_clips[idx - 1].1.timeline_out > clip.timeline_in + 1e-3 {
            // Overlapping clips require compositing/transitions -> FFmpeg filtergraph.
            return Ok(false);
        }
    }

    let mut plans: Vec<ClipExportPlan> = Vec::with_capacity(active_clips.len());
    for &(_, clip) in &active_clips {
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
                .map(|r| (r.num as u32, r.den as u32))
                .unwrap_or((30, 1));
            first_dims = Some((vp.width, vp.height, fn_n, fn_d));
        }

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

    let Some((src_w, src_h, src_fps_num, src_fps_den)) = first_dims else {
        return Ok(false);
    };
    let target_w = (preset.width.unwrap_or(src_w) & !1).max(2);
    let target_h = (preset.height.unwrap_or(src_h) & !1).max(2);
    let (fps_num, fps_den) = if let Some(fps) = preset.fps.filter(|f| *f > 0.0) {
        ((fps.round() as u32).max(1), 1)
    } else {
        (src_fps_num, src_fps_den)
    };

    let video_tb = TimeBase::new(fps_den, fps_num).map_err(|e| e.to_string())?;
    let audio_tb = TimeBase::new(1, 48_000).map_err(|e| e.to_string())?;
    let mut cfg = ExportConfig::new(target_w, target_h, fps_num, fps_den);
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
                Ok((sid, DecodedFrame::Video(mut vf))) if sid == video_stream.id => {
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
                            ScaleAlgorithm::Bilinear,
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

    exporter.finish(Some(&token)).map_err(|e| e.to_string())?;
    let _ = tx.send(ExportMessage::Progress(100.0));
    log::info!(
        "prisM. Engine: exported {} ({} clip(s))",
        output_path,
        plans.len()
    );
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

        let mut preset = ExportPreset::default();
        preset.width = Some(32);
        preset.height = Some(32);
        preset.fps = Some(30.0);
        preset.loudness_norm = LoudnessNorm::Off;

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
}
