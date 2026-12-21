//! Strangler-pattern adapter connecting `triM` to **prisM. Engine** for
//! zero-FFmpeg container probing, frame-accurate seeking, and MP4 export.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use image::{RgbImage, RgbaImage};

use media_audio::{convert_audio_frame, ChannelLayout, SampleFormat, SampleLayout};
use media_codecs::DecodedFrame;
use media_core::{CodecId, MediaError, MediaType, TimeBase, Timestamp};
use media_engine::{
    CancellationToken, ExportConfig, ExportSession, MediaSession, ThumbnailConfig,
    ThumbnailSeekMode, WaveformConfig,
};
use media_video::{
    scale_video_frame_pooled, yuv420p_to_rgba8_pooled, FramePool, PixelFormat, ScaleAlgorithm,
    VideoFramePool,
};
use trim_core::lru::LruCache;
use trim_core::media::{MediaItem, MediaType as TrimMediaType};

use crate::frame_pool::FrameBufferPool;

/// Shared bounded frame pool used by `prism_backend` decode/scale calls.
const MAX_VIDEO_DIM: u32 = 16_384;
const MAX_FILMSTRIP_STRIP_W: u32 = 32_768;
const SEEK_POOL_CAPACITY: usize = 4;

fn force_prism_native() -> bool {
    std::env::var_os("TRIM_FORCE_PRISM").is_some_and(|v| v != "0" && !v.is_empty())
}

fn open_video_session(
    path: impl AsRef<Path>,
) -> media_core::Result<MediaSession<Box<dyn media_container::Demuxer>>> {
    #[cfg(all(feature = "vaapi", target_os = "linux"))]
    {
        MediaSession::open_path_prefer_hw(path)
    }
    #[cfg(not(all(feature = "vaapi", target_os = "linux")))]
    {
        MediaSession::open_path_builtin(path)
    }
}

fn should_defer_high_res(codec_id: &CodecId, width: u32, height: u32) -> bool {
    if force_prism_native() {
        return false;
    }
    #[cfg(all(feature = "vaapi", target_os = "linux"))]
    if matches!(codec_id, CodecId::H264 | CodecId::H265 | CodecId::Vp9) {
        return false;
    }
    let _ = codec_id;
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    pixels > 1920 * 1080
        && crate::ffmpeg::probe_working_hwaccel()
            .as_ffmpeg_flag()
            .is_some()
}

fn shared_pool() -> &'static VideoFramePool {
    static POOL: OnceLock<VideoFramePool> = OnceLock::new();
    POOL.get_or_init(|| VideoFramePool::new(8, 128 * 1024 * 1024))
}

struct PrismSessionEntry {
    session: MediaSession<Box<dyn media_container::Demuxer>>,
    stream_id: media_core::StreamId,
    time_base: TimeBase,
    file_len: u64,
    modified: Option<SystemTime>,
}

fn video_seek_pool() -> &'static Mutex<LruCache<PathBuf, PrismSessionEntry>> {
    static POOL: OnceLock<Mutex<LruCache<PathBuf, PrismSessionEntry>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(LruCache::with_capacity(SEEK_POOL_CAPACITY)))
}

fn audio_seek_pool() -> &'static Mutex<LruCache<PathBuf, PrismSessionEntry>> {
    static POOL: OnceLock<Mutex<LruCache<PathBuf, PrismSessionEntry>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(LruCache::with_capacity(SEEK_POOL_CAPACITY)))
}

fn file_fingerprint(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
}

fn take_or_open_session(
    pool: &Mutex<LruCache<PathBuf, PrismSessionEntry>>,
    path: &Path,
    media_type: MediaType,
) -> Result<Option<(PrismSessionEntry, bool)>, String> {
    let fp = file_fingerprint(path);
    if let Some((file_len, modified)) = fp {
        if let Some(entry) = pool
            .lock()
            .ok()
            .and_then(|mut cache| cache.remove(&path.to_path_buf()))
            .filter(|e| e.file_len == file_len && e.modified == modified)
        {
            return Ok(Some((entry, true)));
        }
    }

    let session = match MediaSession::open_path_builtin(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let Some(stream) = session
        .media_info()
        .streams
        .iter()
        .find(|s| s.media_type == media_type)
        .cloned()
    else {
        return Ok(None);
    };

    if !session.has_decoder(stream.id) {
        return Ok(None);
    }

    let (file_len, modified) = fp.unwrap_or((0, None));
    Ok(Some((
        PrismSessionEntry {
            session,
            stream_id: stream.id,
            time_base: stream.time_base,
            file_len,
            modified,
        },
        false,
    )))
}

fn return_session(
    pool: &Mutex<LruCache<PathBuf, PrismSessionEntry>>,
    path: &Path,
    entry: PrismSessionEntry,
) {
    if let Ok(mut cache) = pool.lock() {
        cache.insert(path.to_path_buf(), entry);
    }
}

fn copy_rgba_frame_to_pooled_vec(
    frame: &media_video::VideoFrame,
    frame_pool: &FrameBufferPool,
) -> Result<Vec<u8>, String> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| "RGBA row size overflow".to_owned())?;
    let total_bytes = row_bytes
        .checked_mul(h)
        .ok_or_else(|| "RGBA buffer size overflow".to_owned())?;
    let plane = frame
        .buffer
        .plane(0)
        .ok_or_else(|| "missing RGBA plane".to_owned())?;
    let stride = plane.stride();
    let data = plane.data();

    let mut out = frame_pool.checkout(total_bytes);
    if stride == row_bytes && data.len() >= total_bytes {
        out.copy_from_slice(&data[..total_bytes]);
        return Ok(out);
    }

    for y in 0..h {
        let src_off = y
            .checked_mul(stride)
            .ok_or_else(|| "RGBA source offset overflow".to_owned())?;
        let src_end = src_off
            .checked_add(row_bytes)
            .ok_or_else(|| "RGBA source end overflow".to_owned())?;
        let dst_off = y
            .checked_mul(row_bytes)
            .ok_or_else(|| "RGBA dest offset overflow".to_owned())?;
        let dst_end = dst_off + row_bytes;
        let Some(src_row) = data.get(src_off..src_end) else {
            frame_pool.checkin(out);
            return Err("RGBA plane row out of bounds".to_owned());
        };
        out[dst_off..dst_end].copy_from_slice(src_row);
    }
    Ok(out)
}

fn pack_plane_tight(
    plane: &media_video::Plane,
    width: usize,
    height: usize,
) -> Result<Vec<u8>, String> {
    let total = width
        .checked_mul(height)
        .ok_or_else(|| "plane size overflow".to_owned())?;
    let stride = plane.stride();
    let data = plane.data();
    if stride == width && data.len() >= total {
        return Ok(data[..total].to_vec());
    }
    let mut out = vec![0u8; total];
    for row in 0..height {
        let src_off = row
            .checked_mul(stride)
            .ok_or_else(|| "plane row offset overflow".to_owned())?;
        let src_end = src_off
            .checked_add(width)
            .ok_or_else(|| "plane row end overflow".to_owned())?;
        let dst_off = row * width;
        let src = data
            .get(src_off..src_end)
            .ok_or_else(|| "plane row out of bounds".to_owned())?;
        out[dst_off..dst_off + width].copy_from_slice(src);
    }
    Ok(out)
}

fn pack_yuv420p_planes(frame: &media_video::VideoFrame) -> Result<crate::Yuv420pPlanes, String> {
    let planes = frame.buffer.planes();
    if planes.len() < 3 {
        return Err("missing YUV420p planes".to_owned());
    }
    let w = frame.width as usize;
    let h = frame.height as usize;
    let uv_w = w.div_ceil(2);
    let uv_h = h.div_ceil(2);
    let y = pack_plane_tight(&planes[0], w, h)?;
    let u = pack_plane_tight(&planes[1], uv_w, uv_h)?;
    let v = pack_plane_tight(&planes[2], uv_w, uv_h)?;
    Ok(crate::Yuv420pPlanes {
        width: frame.width,
        height: frame.height,
        y,
        u,
        v,
    })
}

/// Lightweight container/stream summary produced natively without spawning `ffprobe`.
#[derive(Debug, Clone, PartialEq)]
pub struct PrismProbeSummary {
    /// Container format name (e.g. `"mp4"`, `"matroska"`).
    pub format_name: String,
    /// Duration in seconds, if known.
    pub duration_secs: Option<f64>,
    /// Primary video stream width, if present.
    pub width: Option<u32>,
    /// Primary video stream height, if present.
    pub height: Option<u32>,
    /// Video codec name, if present.
    pub video_codec: Option<String>,
    /// Audio sample rate in Hz, if present.
    pub audio_sample_rate: Option<u32>,
    /// Audio codec name, if present.
    pub audio_codec: Option<String>,
}

/// Probes `path` using **prisM. Engine** (`MP4`/`MOV`/`fMP4`/`MKV`/`WebM`).
///
/// Returns `Ok(None)` when the container or codec is unsupported so `triM`
/// can fall back cleanly to `FFprobeAnalyzer`.
pub fn probe_media_prism(path: impl AsRef<Path>) -> Result<Option<PrismProbeSummary>, String> {
    let session = match MediaSession::open_path_builtin(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let info = session.media_info();
    let video = info
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Video);
    let audio = info
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Audio);

    if let Some(v) = video {
        if !session.has_decoder(v.id) {
            return Ok(None);
        }
    }

    Ok(Some(PrismProbeSummary {
        format_name: info.format_name.clone(),
        duration_secs: info.duration.map(|d| d.as_secs_f64()),
        width: video.and_then(|s| s.codec.video.as_ref().map(|v| v.width)),
        height: video.and_then(|s| s.codec.video.as_ref().map(|v| v.height)),
        video_codec: video.map(|s| s.codec.codec_id.name().to_owned()),
        audio_sample_rate: audio.and_then(|s| s.codec.audio.as_ref().map(|a| a.sample_rate)),
        audio_codec: audio.map(|s| s.codec.codec_id.name().to_owned()),
    }))
}

/// Builds a full [`MediaItem`] natively via **prisM. Engine** without spawning `ffprobe`.
///
/// Returns `None` when the container/codec is unsupported or key metadata is missing so
/// `FFprobeAnalyzer` can fall back cleanly.
pub fn analyze_with_prism(path: &Path) -> Option<MediaItem> {
    let session = MediaSession::open_path_builtin(path).ok()?;
    let info = session.media_info();
    let video = info
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Video);
    let audio = info
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Audio);

    if let Some(v) = video {
        if !session.has_decoder(v.id) {
            return None;
        }
    }
    if video.is_none() && audio.is_none() {
        return None;
    }

    let duration = info
        .duration
        .map(|d| d.as_secs_f64())
        .filter(|&d| d > 0.0)?;
    let mut item = MediaItem::new(path);
    item.media_type = if video.is_some() {
        TrimMediaType::Video
    } else {
        TrimMediaType::Audio
    };
    item.duration = duration;
    item.file_size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);

    if let Some(vs) = video {
        if let Some(vp) = vs.codec.video.as_ref() {
            item.width = vp.width;
            item.height = vp.height;
            if let Some(fps) = vp.frame_rate {
                if fps.den > 0 {
                    item.fps = f64::from(fps.num) / f64::from(fps.den);
                }
            }
        }
        item.video_codec = vs.codec.codec_id.name().to_owned();
        if let Some(tc) = vs.start_timecode() {
            item.timecode_start = Some(tc.to_owned());
        }
    }

    if let Some(au) = audio {
        item.audio_codec = au.codec.codec_id.name().to_owned();
        if let Some(ap) = au.codec.audio.as_ref() {
            item.audio_channels = u32::from(ap.channels);
            item.audio_sample_rate = ap.sample_rate;
        }
    }

    log::info!(
        "prisM. Engine: probed {} ({}x{}, video={:?}, audio={:?})",
        path.display(),
        item.width,
        item.height,
        item.video_codec,
        item.audio_codec
    );
    Some(item)
}

/// Decodes a single RGBA8 frame at `timestamp_secs` using **prisM. Engine**,
/// optionally scaling to `target_size`.
///
/// Returns `Ok(None)` on unsupported containers/codecs so `triM` falls back to FFmpeg.
pub fn decode_frame_prism(
    path: impl AsRef<Path>,
    timestamp_secs: f64,
    target_size: Option<(u32, u32)>,
) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
    let path_ref = path.as_ref();
    let Some((mut entry, _reused)) =
        take_or_open_session(video_seek_pool(), path_ref, MediaType::Video)?
    else {
        return Ok(None);
    };

    if let Some(stream) = entry.session.media_info().stream(entry.stream_id) {
        if let Some(vp) = stream.codec.video.as_ref() {
            if should_defer_high_res(&stream.codec.codec_id, vp.width, vp.height) {
                return_session(video_seek_pool(), path_ref, entry);
                return Ok(None);
            }
        }
    }

    let target_us = (timestamp_secs.max(0.0) * 1_000_000.0).round() as i64;
    let target_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
        .rescale_to(entry.time_base)
        .unwrap_or_else(|| Timestamp::new(0, entry.time_base));

    let seek_res = entry
        .session
        .seek_frame_accurate(entry.stream_id, target_ts, None);

    let decoded = match seek_res {
        Ok(Some((_, DecodedFrame::Video(vf)))) => {
            return_session(video_seek_pool(), path_ref, entry);
            vf
        }
        Ok(Some(_)) | Ok(None) => {
            return_session(video_seek_pool(), path_ref, entry);
            return Ok(None);
        }
        Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_)) => {
            return Ok(None);
        }
        Err(err) => return Err(err.to_string()),
    };

    let pool = shared_pool();
    // Scale in Yuv420p before converting to Rgba8 so color conversion runs on target_size (e.g. 9x fewer pixels for 1080p->360p).
    let final_frame = if decoded.format == PixelFormat::Yuv420p {
        let scaled_yuv = match target_size {
            Some((w, h)) if w > 0 && h > 0 && (w != decoded.width || h != decoded.height) => {
                let s = scale_video_frame_pooled(&decoded, w, h, ScaleAlgorithm::Bilinear, pool)
                    .map_err(|e| e.to_string())?;
                Some(s)
            }
            _ => None,
        };
        let src_yuv = scaled_yuv.as_ref().unwrap_or(&decoded);
        let rgba = yuv420p_to_rgba8_pooled(src_yuv, pool).map_err(|e| e.to_string())?;
        if let Some(s) = scaled_yuv {
            pool.release(s);
        }
        rgba
    } else {
        match target_size {
            Some((w, h)) if w > 0 && h > 0 && (w != decoded.width || h != decoded.height) => {
                scale_video_frame_pooled(&decoded, w, h, ScaleAlgorithm::Bilinear, pool)
                    .map_err(|e| e.to_string())?
            }
            _ => decoded,
        }
    };

    let out_w = final_frame.width;
    let out_h = final_frame.height;
    let bytes = final_frame
        .buffer
        .plane(0)
        .map(|p| p.data().to_vec())
        .ok_or_else(|| "missing RGBA plane".to_owned())?;
    pool.release(final_frame);

    log::debug!("prisM. Engine: decoded frame at {timestamp_secs:.3}s ({out_w}x{out_h})");
    Ok(Some((out_w, out_h, bytes)))
}

/// Output payload delivered by [`stream_forward_prism_with_yuv`].
pub enum PrismStreamPayload {
    Rgba(Arc<RgbaImage>),
    Yuv(Arc<crate::Yuv420pPlanes>),
}

enum PrismStreamSink<'a> {
    Rgba(&'a SyncSender<(f64, Arc<RgbaImage>)>),
    Mixed(&'a SyncSender<(f64, PrismStreamPayload)>),
}

impl PrismStreamSink<'_> {
    fn prefer_yuv(&self) -> bool {
        matches!(self, Self::Mixed(_))
    }

    fn send_rgba(&self, pts: f64, img: Arc<RgbaImage>) -> bool {
        match self {
            Self::Rgba(tx) => tx.send((pts, img)).is_ok(),
            Self::Mixed(tx) => tx.send((pts, PrismStreamPayload::Rgba(img))).is_ok(),
        }
    }

    fn send_yuv(&self, pts: f64, yuv: Arc<crate::Yuv420pPlanes>) -> bool {
        match self {
            Self::Rgba(_) => false,
            Self::Mixed(tx) => tx.send((pts, PrismStreamPayload::Yuv(yuv))).is_ok(),
        }
    }
}

/// Streams continuous forward RGBA8 frames from `path` starting at `source_start_time`
/// into `tx` using **prisM. Engine**.
///
/// Returns `Ok(true)` when streaming ran to EOF or `stop_flag`, or `Ok(false)` when
/// the container/codec is unsupported so `PlaybackStreamer` can fall back to FFmpeg.
pub fn stream_forward_prism(
    path: &str,
    source_start_time: f64,
    target_w: u32,
    target_h: u32,
    stop_flag: &AtomicBool,
    tx: &SyncSender<(f64, Arc<RgbaImage>)>,
    frame_pool: &FrameBufferPool,
) -> Result<bool, String> {
    stream_forward_prism_inner(
        path,
        source_start_time,
        target_w,
        target_h,
        stop_flag,
        PrismStreamSink::Rgba(tx),
        frame_pool,
    )
}

/// Streams continuous forward frames, delivering native `Yuv420pPlanes` directly
/// when the decoder outputs YUV420p so the GPU shader can perform color conversion.
pub fn stream_forward_prism_with_yuv(
    path: &str,
    source_start_time: f64,
    target_w: u32,
    target_h: u32,
    stop_flag: &AtomicBool,
    tx: &SyncSender<(f64, PrismStreamPayload)>,
    frame_pool: &FrameBufferPool,
) -> Result<bool, String> {
    stream_forward_prism_inner(
        path,
        source_start_time,
        target_w,
        target_h,
        stop_flag,
        PrismStreamSink::Mixed(tx),
        frame_pool,
    )
}

fn stream_forward_prism_inner(
    path: &str,
    source_start_time: f64,
    target_w: u32,
    target_h: u32,
    stop_flag: &AtomicBool,
    sink: PrismStreamSink<'_>,
    frame_pool: &FrameBufferPool,
) -> Result<bool, String> {
    let mut session = match open_video_session(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(false),
        Err(err) => return Err(err.to_string()),
    };

    let Some(video_stream) = session
        .media_info()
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

    if let Some(vp) = video_stream.codec.video.as_ref() {
        if should_defer_high_res(&video_stream.codec.codec_id, vp.width, vp.height) {
            log::info!(
                "prisM. Engine: deferring >1080p stream ({}x{}) to GPU hardware playback",
                vp.width,
                vp.height
            );
            return Ok(false);
        }
    }

    log::info!(
        "prisM. Engine: streaming forward playback for {path} from {source_start_time:.3}s ({target_w}x{target_h})"
    );

    if source_start_time > 0.05 {
        let target_us = (source_start_time * 1_000_000.0).round() as i64;
        let target_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
            .rescale_to(video_stream.time_base)
            .unwrap_or_else(|| Timestamp::new(0, video_stream.time_base));
        if session.seek_keyframe(video_stream.id, target_ts).is_err() {
            return Ok(false);
        }
    }

    let pool = shared_pool();
    loop {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        let decoded = match session.next_frame_for_stream(video_stream.id) {
            Ok(DecodedFrame::Video(vf)) => vf,
            Ok(_) => continue,
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_)) => {
                return Ok(false);
            }
            Err(err) => return Err(err.to_string()),
        };

        let pts_secs = decoded
            .info
            .pts
            .and_then(|v| {
                Timestamp::new(v, decoded.info.time_base)
                    .rescale_to(TimeBase::MICROSECONDS)
                    .map(|us| (us.value as f64) / 1_000_000.0)
            })
            .unwrap_or(0.0);

        if pts_secs + 0.02 < source_start_time {
            continue;
        }

        // Scale in Yuv420p; if GPU YUV is enabled, send planes directly and skip CPU YUV->RGBA.
        let final_frame = if decoded.format == PixelFormat::Yuv420p {
            let scaled_yuv = if target_w > 0
                && target_h > 0
                && (decoded.width != target_w || decoded.height != target_h)
            {
                Some(
                    scale_video_frame_pooled(
                        &decoded,
                        target_w,
                        target_h,
                        ScaleAlgorithm::Nearest,
                        pool,
                    )
                    .map_err(|e| e.to_string())?,
                )
            } else {
                None
            };
            let src_yuv = scaled_yuv.as_ref().unwrap_or(&decoded);
            if sink.prefer_yuv() {
                let planes = pack_yuv420p_planes(src_yuv)?;
                if let Some(s) = scaled_yuv {
                    pool.release(s);
                }
                if !sink.send_yuv(pts_secs, Arc::new(planes)) {
                    break;
                }
                continue;
            }
            let rgba = yuv420p_to_rgba8_pooled(src_yuv, pool).map_err(|e| e.to_string())?;
            if let Some(s) = scaled_yuv {
                pool.release(s);
            }
            rgba
        } else if target_w > 0
            && target_h > 0
            && (decoded.width != target_w || decoded.height != target_h)
        {
            scale_video_frame_pooled(&decoded, target_w, target_h, ScaleAlgorithm::Bilinear, pool)
                .map_err(|e| e.to_string())?
        } else {
            decoded
        };

        let w = final_frame.width;
        let h = final_frame.height;
        let bytes = copy_rgba_frame_to_pooled_vec(&final_frame, frame_pool)?;
        pool.release(final_frame);

        if let Some(img) = RgbaImage::from_raw(w, h, bytes) {
            if !sink.send_rgba(pts_secs, Arc::new(img)) {
                break;
            }
        }
    }

    Ok(true)
}

/// Streams reverse playback in 2.0s chunks from `source_start_time` down to `source_in`
/// using **prisM. Engine**, reversing each chunk in memory before pushing to `tx`.
///
/// Returns `Ok(true)` when streaming ran to `source_in` or `stop_flag`, or `Ok(false)`
/// when the container/codec is unsupported so `PlaybackStreamer` falls back to FFmpeg.
pub fn stream_reverse_prism(
    path: &str,
    source_in: f64,
    source_start_time: f64,
    target_w: u32,
    target_h: u32,
    stop_flag: &AtomicBool,
    tx: &SyncSender<(f64, Arc<RgbaImage>)>,
) -> Result<bool, String> {
    let mut session = match open_video_session(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(false),
        Err(err) => return Err(err.to_string()),
    };

    let Some(video_stream) = session
        .media_info()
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

    if let Some(vp) = video_stream.codec.video.as_ref() {
        if should_defer_high_res(&video_stream.codec.codec_id, vp.width, vp.height) {
            log::info!(
                "prisM. Engine: deferring >1080p stream ({}x{}) to GPU hardware playback",
                vp.width,
                vp.height
            );
            return Ok(false);
        }
    }

    log::info!(
        "prisM. Engine: streaming reverse playback for {path} from {source_start_time:.3}s down to {source_in:.3}s ({target_w}x{target_h})"
    );

    let chunk_dur = 2.0;
    let mut curr_end = source_start_time;
    let pool = shared_pool();
    let mut sent_any = false;

    while !stop_flag.load(Ordering::Acquire) && curr_end > source_in + 0.005 {
        let curr_start = (curr_end - chunk_dur).max(source_in);
        if curr_end - curr_start <= 0.001 {
            break;
        }

        let target_us = (curr_start.max(0.0) * 1_000_000.0).round() as i64;
        let target_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
            .rescale_to(video_stream.time_base)
            .unwrap_or_else(|| Timestamp::new(0, video_stream.time_base));
        if session.seek_keyframe(video_stream.id, target_ts).is_err() {
            return if sent_any { Ok(true) } else { Ok(false) };
        }

        let mut chunk_frames: Vec<(f64, Arc<RgbaImage>)> = Vec::new();
        loop {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            let decoded = match session.next_frame_for_stream(video_stream.id) {
                Ok(DecodedFrame::Video(vf)) => vf,
                Ok(_) => continue,
                Err(MediaError::EndOfStream) => break,
                Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                    if !sent_any && chunk_frames.is_empty() =>
                {
                    return Ok(false);
                }
                Err(err) => return Err(err.to_string()),
            };

            let pts_secs = decoded
                .info
                .pts
                .and_then(|v| {
                    Timestamp::new(v, decoded.info.time_base)
                        .rescale_to(TimeBase::MICROSECONDS)
                        .map(|us| (us.value as f64) / 1_000_000.0)
                })
                .unwrap_or(0.0);

            if pts_secs + 0.02 < curr_start {
                continue;
            }
            if pts_secs > curr_end + 0.001 {
                break;
            }

            let final_frame = if decoded.format == PixelFormat::Yuv420p {
                let scaled_yuv = if target_w > 0
                    && target_h > 0
                    && (decoded.width != target_w || decoded.height != target_h)
                {
                    Some(
                        scale_video_frame_pooled(
                            &decoded,
                            target_w,
                            target_h,
                            ScaleAlgorithm::Bilinear,
                            pool,
                        )
                        .map_err(|e| e.to_string())?,
                    )
                } else {
                    None
                };
                let src_yuv = scaled_yuv.as_ref().unwrap_or(&decoded);
                let rgba = yuv420p_to_rgba8_pooled(src_yuv, pool).map_err(|e| e.to_string())?;
                if let Some(s) = scaled_yuv {
                    pool.release(s);
                }
                rgba
            } else if target_w > 0
                && target_h > 0
                && (decoded.width != target_w || decoded.height != target_h)
            {
                scale_video_frame_pooled(
                    &decoded,
                    target_w,
                    target_h,
                    ScaleAlgorithm::Bilinear,
                    pool,
                )
                .map_err(|e| e.to_string())?
            } else {
                decoded
            };

            let w = final_frame.width;
            let h = final_frame.height;
            let bytes = final_frame
                .buffer
                .plane(0)
                .map(|p| p.data().to_vec())
                .ok_or_else(|| "missing RGBA plane".to_owned())?;
            pool.release(final_frame);

            if let Some(img) = RgbaImage::from_raw(w, h, bytes) {
                chunk_frames.push((pts_secs, Arc::new(img)));
            }
        }

        chunk_frames.reverse();
        for frame in chunk_frames {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            if tx.send(frame).is_err() {
                return Ok(true);
            }
            sent_any = true;
        }

        curr_end = curr_start;
    }

    Ok(true)
}

/// Decodes an 8-tile (or `tile_count`-tile) horizontal RGB filmstrip image from `path`
/// using **prisM. Engine**, scaling and center-cropping each tile to `tile_w x tile_h`.
///
/// Returns `Ok(None)` on unsupported containers/codecs so `ThumbnailGenerator` falls back to FFmpeg.
pub fn decode_filmstrip_prism(
    path: impl AsRef<Path>,
    duration_secs: f64,
    tile_count: usize,
    tile_w: u32,
    tile_h: u32,
) -> Result<Option<RgbImage>, String> {
    if tile_count == 0 || tile_w == 0 || tile_h == 0 || tile_h > MAX_VIDEO_DIM {
        return Ok(None);
    }
    let Ok(tile_count_u32) = u32::try_from(tile_count) else {
        return Ok(None);
    };
    let Some(strip_w) = tile_w.checked_mul(tile_count_u32) else {
        return Ok(None);
    };
    if strip_w == 0 || strip_w > MAX_FILMSTRIP_STRIP_W {
        return Ok(None);
    }

    let mut session = match MediaSession::open_path_builtin(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let Some(video_stream) = session
        .media_info()
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
    else {
        return Ok(None);
    };

    if !session.has_decoder(video_stream.id) {
        return Ok(None);
    }

    let dur = if duration_secs.is_finite() {
        duration_secs.max(0.8)
    } else {
        0.8
    };
    let dur_us = (dur * 1_000_000.0).round() as i64;
    let mut cfg = ThumbnailConfig::uniform(dur_us, tile_count, tile_w, tile_h);
    cfg.seek_mode = ThumbnailSeekMode::Adaptive;

    let tiles = match session.extract_thumbnail_strip(&cfg, None) {
        Ok(tiles) if tiles.len() == tile_count => tiles,
        Ok(_) => return Ok(None),
        Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_)) => {
            return Ok(None);
        }
        Err(err) => return Err(err.to_string()),
    };

    let mut strip = RgbImage::new(strip_w, tile_h);
    for (idx, tile) in tiles.into_iter().enumerate() {
        let Some(plane) = tile.frame.buffer.plane(0) else {
            return Ok(None);
        };
        let stride = plane.stride();
        let data = plane.data();
        let x_offset = idx as u32 * tile_w;

        for y in 0..tile_h {
            let Some(row) = (y as usize)
                .checked_mul(stride)
                .and_then(|off| data.get(off..))
            else {
                continue;
            };
            for x in 0..tile_w {
                let sx = x as usize * 4;
                if sx + 2 < row.len() {
                    strip.put_pixel(
                        x_offset + x,
                        y,
                        image::Rgb([row[sx], row[sx + 1], row[sx + 2]]),
                    );
                }
            }
        }
    }

    Ok(Some(strip))
}

/// Streams audio waveform `[min, max]` peak pairs directly from `path` using **prisM. Engine**
/// without buffering the full uncompressed PCM track in memory.
///
/// Returns `Ok(None)` when the container/codec is unsupported or has no audio stream so
/// `WaveformGenerator` can fall back cleanly to FFmpeg.
pub fn extract_waveform_peaks_prism(
    path: impl AsRef<Path>,
    points_per_second: u32,
) -> Result<Option<Vec<[f32; 2]>>, String> {
    let mut session = match MediaSession::open_path_builtin(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let Some(audio_stream) = session
        .media_info()
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Audio)
        .cloned()
    else {
        return Ok(None);
    };

    if !session.has_decoder(audio_stream.id) {
        return Ok(None);
    }

    let cfg = WaveformConfig {
        points_per_second: points_per_second.max(1),
        ..Default::default()
    };
    match session.extract_waveform(cfg, None) {
        Ok(wf) if wf.peaks.is_empty() => Ok(None),
        Ok(wf) => Ok(Some(wf.peaks.into_iter().map(|p| [p.min, p.max]).collect())),
        Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_)) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

/// Extracts mono `s16le` PCM bytes at `target_sample_rate` from `path` using **prisM. Engine**.
///
/// Returns `Ok(None)` when the container/codec is unsupported or has no audio stream so
/// `WaveformGenerator` can fall back cleanly to FFmpeg.
pub fn extract_audio_pcm_prism(
    path: impl AsRef<Path>,
    target_sample_rate: u32,
) -> Result<Option<Vec<u8>>, String> {
    const MAX_WAVEFORM_PCM_BYTES: usize = 128 * 1024 * 1024;

    let mut session = match MediaSession::open_path_builtin(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let Some(audio_stream) = session
        .media_info()
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Audio)
        .cloned()
    else {
        return Ok(None);
    };

    if !session.has_decoder(audio_stream.id) {
        return Ok(None);
    }

    let mut raw_pcm = Vec::new();
    loop {
        if raw_pcm.len() >= MAX_WAVEFORM_PCM_BYTES {
            break;
        }
        match session.next_frame_for_stream(audio_stream.id) {
            Ok(DecodedFrame::Audio(af)) => {
                let converted = convert_audio_frame(
                    &af,
                    target_sample_rate.max(1),
                    ChannelLayout::Mono,
                    SampleFormat::I16,
                    SampleLayout::Interleaved,
                )
                .map_err(|e| e.to_string())?;
                if let Some(plane) = converted.buffer.plane(0) {
                    let remaining = MAX_WAVEFORM_PCM_BYTES - raw_pcm.len();
                    let take = plane.len().min(remaining);
                    raw_pcm.extend_from_slice(&plane[..take]);
                }
            }
            Ok(DecodedFrame::Video(_)) => {}
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                if raw_pcm.is_empty() =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    if raw_pcm.is_empty() {
        Ok(None)
    } else {
        Ok(Some(raw_pcm))
    }
}

/// Extracts a 16 kHz mono `s16le` WAV file for local Whisper transcription using **prisM. Engine**.
///
/// Returns `Ok(false)` when the container/codec is unsupported or has no audio stream so
/// `transcribe.rs` can fall back cleanly to FFmpeg.
pub fn extract_wav_for_whisper_prism(
    media_path: impl AsRef<Path>,
    output_wav: impl AsRef<Path>,
) -> Result<bool, String> {
    let mut session = match MediaSession::open_path_builtin(media_path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(false),
        Err(err) => return Err(err.to_string()),
    };

    let Some(audio_stream) = session
        .media_info()
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Audio)
        .cloned()
    else {
        return Ok(false);
    };

    if !session.has_decoder(audio_stream.id) {
        return Ok(false);
    }

    let mut wav =
        media_engine::WavExportSession::create(output_wav, 16_000, 1).map_err(|e| e.to_string())?;
    let mut wrote_any = false;
    loop {
        match session.next_frame_for_stream(audio_stream.id) {
            Ok(DecodedFrame::Audio(af)) => {
                let converted = convert_audio_frame(
                    &af,
                    16_000,
                    ChannelLayout::Mono,
                    SampleFormat::I16,
                    SampleLayout::Interleaved,
                )
                .map_err(|e| e.to_string())?;
                wav.push_audio(&converted, None)
                    .map_err(|e| e.to_string())?;
                wrote_any = true;
            }
            Ok(DecodedFrame::Video(_)) => {}
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                if !wrote_any =>
            {
                return Ok(false);
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    if !wrote_any {
        return Ok(false);
    }
    wav.finish(None).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Decodes stereo `s16le` (`[i16; 2]`) PCM samples at `target_sample_rate` from `path`
/// using **prisM. Engine**, optionally windowed to `[start_secs, start_secs + duration_secs]`.
///
/// Returns `Ok(None)` when the container/codec is unsupported or has no audio stream so
/// `audio/mixer.rs` can fall back cleanly to FFmpeg.
pub fn extract_audio_stereo_pcm_prism(
    path: impl AsRef<Path>,
    target_sample_rate: u32,
    start_secs: Option<f64>,
    duration_secs: Option<f64>,
) -> Result<Option<Vec<[i16; 2]>>, String> {
    const MAX_PCM_SAMPLES: usize = 128 * 1024 * 1024; // 512 MiB of [i16; 2]

    let path_ref = path.as_ref();
    let Some((mut entry, reused)) =
        take_or_open_session(audio_seek_pool(), path_ref, MediaType::Audio)?
    else {
        return Ok(None);
    };

    let start_s = start_secs.unwrap_or(0.0).max(0.0);
    if reused || start_s > 0.05 {
        // Seek slightly before `start_s` so MDCT-based codecs (AAC/Vorbis/Opus) warm up
        // overlap-add state before we start collecting samples at `start_s`.
        let warmup_s = (start_s - 0.1).max(0.0);
        let target_us = (warmup_s * 1_000_000.0).round() as i64;
        let seek_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
            .rescale_to(entry.time_base)
            .unwrap_or_else(|| Timestamp::new(0, entry.time_base));
        if entry
            .session
            .seek_keyframe(entry.stream_id, seek_ts)
            .is_err()
        {
            return Ok(None);
        }
    }

    let max_samples = match duration_secs {
        Some(d) if d > 0.0 => {
            ((d * f64::from(target_sample_rate.max(1))).ceil() as usize).min(MAX_PCM_SAMPLES)
        }
        _ => MAX_PCM_SAMPLES,
    };
    let end_s = duration_secs.map(|d| start_s + d.max(0.0));

    let mut samples: Vec<[i16; 2]> = Vec::new();
    loop {
        if samples.len() >= max_samples {
            break;
        }
        match entry.session.next_frame_for_stream(entry.stream_id) {
            Ok(DecodedFrame::Audio(af)) => {
                let pts_secs = af
                    .info
                    .pts
                    .and_then(|p| {
                        Timestamp::new(p, af.info.time_base)
                            .rescale_to(TimeBase::MICROSECONDS)
                            .map(|t| t.value as f64 / 1_000_000.0)
                    })
                    .unwrap_or(0.0);
                if let Some(es) = end_s {
                    if pts_secs > es + 0.05 {
                        break;
                    }
                }

                let converted = convert_audio_frame(
                    &af,
                    target_sample_rate.max(1),
                    ChannelLayout::Stereo,
                    SampleFormat::I16,
                    SampleLayout::Interleaved,
                )
                .map_err(|e| e.to_string())?;
                if let Some(plane) = converted.buffer.plane(0) {
                    let (chunks, _) = plane.as_chunks::<4>();
                    let sr_f = f64::from(target_sample_rate.max(1));
                    let frame_dur = chunks.len() as f64 / sr_f;
                    if start_s > 0.0 && pts_secs + frame_dur <= start_s {
                        continue;
                    }
                    let skip = if start_s > 0.0 && pts_secs < start_s {
                        ((start_s - pts_secs) * sr_f).round() as usize
                    } else {
                        0
                    };
                    let slice = &chunks[skip.min(chunks.len())..];
                    let remaining = max_samples - samples.len();
                    let take = slice.len().min(remaining);
                    samples.reserve(take);
                    for c in &slice[..take] {
                        samples.push([
                            i16::from_le_bytes([c[0], c[1]]),
                            i16::from_le_bytes([c[2], c[3]]),
                        ]);
                    }
                }
            }
            Ok(DecodedFrame::Video(_)) => {}
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                if samples.is_empty() =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    return_session(audio_seek_pool(), path_ref, entry);
    if samples.is_empty() {
        Ok(None)
    } else {
        Ok(Some(samples))
    }
}

/// Generates a standardized 720p H.264/AAC MP4 proxy file using **prisM. Engine**.
///
/// Returns `Ok(true)` when proxy generation succeeded, `Ok(false)` when the source
/// container or codecs are unsupported so `proxy.rs` falls back to FFmpeg.
pub fn generate_proxy_prism(src: &Path, out: &Path, cancel: &AtomicBool) -> Result<bool, String> {
    let mut session = match MediaSession::open_path_builtin(src) {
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
    let (src_w, src_h) = (vp.width, vp.height);
    if src_w < 2 || src_h < 2 {
        return Ok(false);
    }

    let (target_w, target_h) = if src_h > 720 {
        let w = ((src_w as f64 * 720.0 / src_h as f64).round() as u32) & !1;
        (w.max(2), 720)
    } else {
        ((src_w & !1).max(2), (src_h & !1).max(2))
    };

    let (fps_num, fps_den) = vp
        .frame_rate
        .filter(|r| r.num > 0 && r.den > 0)
        .map(|r| (r.num, r.den))
        .unwrap_or((30, 1));

    let mut cfg = ExportConfig::new(target_w, target_h, fps_num, fps_den);
    if audio_stream.is_none() {
        cfg.audio = None;
    }

    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_out = out.with_extension(format!("prism.tmp.{}.mp4", std::process::id()));
    let mut exporter = match ExportSession::create(&tmp_out, cfg) {
        Ok(e) => e,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_out);
            return Err(err.to_string());
        }
    };

    let token = CancellationToken::new();
    let pool = shared_pool();
    let audio_id = audio_stream.as_ref().map(|s| s.id);
    let mut pushed_any = false;

    loop {
        if cancel.load(Ordering::Acquire) {
            token.cancel();
            drop(exporter);
            let _ = std::fs::remove_file(&tmp_out);
            return Err("Proxy oluşturma iptal edildi.".to_string());
        }

        match session.next_frame() {
            Ok((sid, DecodedFrame::Video(vf))) if sid == video_stream.id => {
                if vf.format != PixelFormat::Yuv420p {
                    drop(exporter);
                    let _ = std::fs::remove_file(&tmp_out);
                    return Ok(false);
                }
                if vf.width == target_w && vf.height == target_h {
                    if let Err(err) = exporter.push_video(&vf, Some(&token)) {
                        let _ = std::fs::remove_file(&tmp_out);
                        return Err(err.to_string());
                    }
                } else {
                    let scaled = match scale_video_frame_pooled(
                        &vf,
                        target_w,
                        target_h,
                        ScaleAlgorithm::Bilinear,
                        pool,
                    ) {
                        Ok(s) => s,
                        Err(err) => {
                            let _ = std::fs::remove_file(&tmp_out);
                            return Err(err.to_string());
                        }
                    };
                    let res = exporter.push_video(&scaled, Some(&token));
                    pool.release(scaled);
                    if let Err(err) = res {
                        let _ = std::fs::remove_file(&tmp_out);
                        return Err(err.to_string());
                    }
                }
                pushed_any = true;
            }
            Ok((sid, DecodedFrame::Audio(af))) if audio_id == Some(sid) => {
                if let Err(err) = exporter.push_audio(&af, Some(&token)) {
                    let _ = std::fs::remove_file(&tmp_out);
                    return Err(err.to_string());
                }
                pushed_any = true;
            }
            Ok(_) => {}
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                if !pushed_any =>
            {
                drop(exporter);
                let _ = std::fs::remove_file(&tmp_out);
                return Ok(false);
            }
            Err(err) => {
                drop(exporter);
                let _ = std::fs::remove_file(&tmp_out);
                return Err(err.to_string());
            }
        }
    }

    if let Err(err) = exporter.finish(Some(&token)) {
        let _ = std::fs::remove_file(&tmp_out);
        return Err(err.to_string());
    }

    std::fs::rename(&tmp_out, out).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_out);
        format!("Proxy dosyası taşınamadı (disk dolu veya izin yok?): {e}")
    })?;
    log::info!(
        "prisM. Engine: generated 720p proxy {} ({target_w}x{target_h})",
        out.display()
    );
    Ok(true)
}

/// Detects scene cut timestamps (in source seconds) within `[source_in, source_out]`
/// using **prisM. Engine** by measuring normalized frame-to-frame luma MAD.
///
/// Returns `Ok(None)` on unsupported containers/codecs so `scene_detect.rs` falls back to FFmpeg.
pub fn detect_scene_changes_prism(
    path: impl AsRef<Path>,
    source_in: f64,
    source_out: f64,
    threshold: f32,
) -> Result<Option<Vec<f64>>, String> {
    let mut session = match MediaSession::open_path_builtin(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let Some(video_stream) = session
        .media_info()
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
    else {
        return Ok(None);
    };

    if !session.has_decoder(video_stream.id) {
        return Ok(None);
    }

    let start_s = source_in.max(0.0);
    if start_s > 0.05 {
        let target_us = (start_s * 1_000_000.0).round() as i64;
        let seek_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
            .rescale_to(video_stream.time_base)
            .unwrap_or_else(|| Timestamp::new(0, video_stream.time_base));
        if session.seek_keyframe(video_stream.id, seek_ts).is_err() {
            return Ok(None);
        }
    }

    let thresh = f64::from(threshold.clamp(0.1, 1.0));
    let mut prev_luma: Option<(u32, u32, Vec<u8>)> = None;
    let mut cuts = Vec::new();
    let mut decoded_any = false;

    loop {
        match session.next_frame_for_stream(video_stream.id) {
            Ok(DecodedFrame::Video(vf)) => {
                let pts_secs = vf
                    .info
                    .pts
                    .and_then(|v| {
                        Timestamp::new(v, vf.info.time_base)
                            .rescale_to(TimeBase::MICROSECONDS)
                            .map(|us| us.value as f64 / 1_000_000.0)
                    })
                    .unwrap_or(0.0);

                if pts_secs + 0.001 < start_s {
                    continue;
                }
                if source_out > start_s && pts_secs > source_out {
                    break;
                }

                if vf.width == 0
                    || vf.height == 0
                    || vf.width > MAX_VIDEO_DIM
                    || vf.height > MAX_VIDEO_DIM
                {
                    continue;
                }
                let Some(y_plane) = vf.buffer.plane(0) else {
                    continue;
                };
                let w = vf.width as usize;
                let h = vf.height as usize;
                let stride = y_plane.stride();
                let data = y_plane.data();

                // Subsample 4x4 grid for fast, resolution-independent MAD scene scoring.
                let cap = (w / 4 + 1).checked_mul(h / 4 + 1).unwrap_or(0);
                let mut curr_sub = Vec::with_capacity(cap);
                for y in (0..h).step_by(4) {
                    let Some(row) = y.checked_mul(stride).and_then(|off| data.get(off..)) else {
                        break;
                    };
                    for x in (0..w).step_by(4) {
                        if x < row.len() {
                            curr_sub.push(row[x]);
                        }
                    }
                }

                if let Some((pw, ph, ref prev)) = prev_luma {
                    if pw == vf.width
                        && ph == vf.height
                        && prev.len() == curr_sub.len()
                        && !prev.is_empty()
                    {
                        let sad: u64 = prev
                            .iter()
                            .zip(curr_sub.iter())
                            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                            .sum();
                        let score = (sad as f64) / (prev.len() as f64 * 255.0);
                        if score > thresh && (pts_secs - start_s) > 0.1 {
                            cuts.push(pts_secs);
                        }
                    }
                }

                prev_luma = Some((vf.width, vf.height, curr_sub));
                decoded_any = true;
            }
            Ok(_) => {}
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                if !decoded_any =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    cuts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    cuts.dedup_by(|a, b| (*a - *b).abs() < 0.25);
    Ok(Some(cuts))
}

/// Detects silent regions `(silence_start, silence_end)` in source seconds within
/// `[source_in, source_out]` using **prisM. Engine**.
///
/// Returns `Ok(None)` on unsupported containers/codecs or missing audio so
/// `silence_detect.rs` falls back cleanly to FFmpeg.
pub fn detect_silence_regions_prism(
    path: impl AsRef<Path>,
    source_in: f64,
    source_out: f64,
    noise_db: f32,
    min_duration: f64,
) -> Result<Option<Vec<(f64, f64)>>, String> {
    const ANALYSIS_RATE: u32 = 16_000;
    const WINDOW_SAMPLES: usize = 320; // 20 ms at 16 kHz

    let mut session = match MediaSession::open_path_builtin(path) {
        Ok(s) => s,
        Err(err) if err.is_unsupported() => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let Some(audio_stream) = session
        .media_info()
        .streams
        .iter()
        .find(|s| s.media_type == MediaType::Audio)
        .cloned()
    else {
        return Ok(None);
    };

    if !session.has_decoder(audio_stream.id) {
        return Ok(None);
    }

    let start_s = source_in.max(0.0);
    if start_s > 0.05 {
        let target_us = (start_s * 1_000_000.0).round() as i64;
        let seek_ts = Timestamp::new(target_us, TimeBase::MICROSECONDS)
            .rescale_to(audio_stream.time_base)
            .unwrap_or_else(|| Timestamp::new(0, audio_stream.time_base));
        if session.seek_keyframe(audio_stream.id, seek_ts).is_err() {
            return Ok(None);
        }
    }

    let noise_lin = 10_f64.powf(f64::from(noise_db.clamp(-90.0, -10.0)) / 20.0);
    let min_dur = min_duration.clamp(0.1, 10.0);

    let mut silences = Vec::new();
    let mut silence_start: Option<f64> = None;
    let mut win_sq_sum = 0.0_f64;
    let mut win_count = 0_usize;
    let mut curr_time = start_s;
    let mut decoded_any = false;
    let win_dt = WINDOW_SAMPLES as f64 / f64::from(ANALYSIS_RATE);

    loop {
        match session.next_frame_for_stream(audio_stream.id) {
            Ok(DecodedFrame::Audio(af)) => {
                let pts_secs = af
                    .info
                    .pts
                    .and_then(|v| {
                        Timestamp::new(v, af.info.time_base)
                            .rescale_to(TimeBase::MICROSECONDS)
                            .map(|us| us.value as f64 / 1_000_000.0)
                    })
                    .unwrap_or(curr_time);

                if pts_secs + 0.05 < start_s {
                    continue;
                }
                if source_out > start_s && pts_secs > source_out {
                    break;
                }

                let converted = convert_audio_frame(
                    &af,
                    ANALYSIS_RATE,
                    ChannelLayout::Mono,
                    SampleFormat::I16,
                    SampleLayout::Interleaved,
                )
                .map_err(|e| e.to_string())?;

                if let Some(plane) = converted.buffer.plane(0) {
                    let (chunks, _) = plane.as_chunks::<2>();
                    for c in chunks {
                        let s = f64::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0;
                        win_sq_sum += s * s;
                        win_count += 1;
                        if win_count == WINDOW_SAMPLES {
                            let rms = (win_sq_sum / WINDOW_SAMPLES as f64).sqrt();
                            let win_end = curr_time + win_dt;
                            if rms < noise_lin {
                                if silence_start.is_none() {
                                    silence_start = Some(curr_time);
                                }
                            } else if let Some(s_start) = silence_start.take() {
                                if curr_time - s_start >= min_dur {
                                    silences.push((s_start, curr_time));
                                }
                            }
                            curr_time = win_end;
                            win_sq_sum = 0.0;
                            win_count = 0;
                        }
                    }
                }
                decoded_any = true;
            }
            Ok(_) => {}
            Err(MediaError::EndOfStream) => break,
            Err(MediaError::UnsupportedCodec(_) | MediaError::UnsupportedFormat(_))
                if !decoded_any =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    if let Some(s_start) = silence_start.take() {
        if curr_time - s_start >= min_dur {
            silences.push((s_start, curr_time));
        }
    }

    Ok(Some(silences))
}

#[cfg(test)]
mod tests {
    use media_core::{FrameInfo, TimeBase};
    use media_engine::{ExportConfig, ExportSession};
    use media_video::{PixelFormat, VideoFrame};

    use super::{decode_frame_prism, probe_media_prism};

    #[test]
    fn prism_backend_probes_and_decodes_native_mp4() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mp4_path = dir.path().join("native_test.mp4");

        let mut cfg = ExportConfig::new(32, 32, 30, 1);
        cfg.video.qp = 0; // Lossless I_PCM
        cfg.audio = None;
        let mut session = ExportSession::create(&mp4_path, cfg).expect("create export");

        let tb = TimeBase::new(1, 30).expect("tb");
        for i in 0..3_i64 {
            let mut info = FrameInfo::new(tb);
            info.pts = Some(i);
            info.duration = Some(1);
            let vf = VideoFrame::allocate(32, 32, PixelFormat::Yuv420p, info).expect("vf");
            session.push_video(&vf, None).expect("push");
        }
        session.finish(None).expect("finish");

        let probe = probe_media_prism(&mp4_path)
            .expect("probe")
            .expect("supported mp4");
        assert_eq!(probe.width, Some(32));
        assert_eq!(probe.height, Some(32));
        assert_eq!(probe.video_codec.as_deref(), Some("h264"));

        let (w, h, rgba) = decode_frame_prism(&mp4_path, 0.0, Some((16, 16)))
            .expect("decode")
            .expect("frame");
        assert_eq!((w, h), (16, 16));
        assert_eq!(rgba.len(), 16 * 16 * 4);
    }

    #[test]
    fn prism_backend_ffmpeg_oracle_h264_aac_parity() {
        if !crate::ffmpeg::is_ffmpeg_available() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let mp4_path = dir.path().join("oracle_ntsc_h264_aac.mp4");
        let out = crate::ffmpeg::ffmpeg_cmd()
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30000/1001:duration=1.0",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1.0",
                "-c:v",
                "libx264",
                "-profile:v",
                "baseline",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-ac",
                "2",
            ])
            .arg(&mp4_path)
            .output()
            .expect("ffmpeg oracle fixture");
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("Unknown encoder") || stderr.contains("Encoder not found") {
                eprintln!("skipping ffmpeg oracle test (missing encoder in ffmpeg): {stderr}");
                return;
            }
            panic!("ffmpeg fixture failed: {stderr}");
        }

        let probe = probe_media_prism(&mp4_path)
            .expect("probe")
            .expect("supported");
        assert_eq!(probe.width, Some(160));
        assert_eq!(probe.height, Some(90));
        assert_eq!(probe.video_codec.as_deref(), Some("h264"));
        assert!(probe.audio_codec.is_some());

        let (dw, dh, drgba) = decode_frame_prism(&mp4_path, 0.5, Some((160, 90)))
            .expect("decode at 0.5s")
            .expect("frame");
        assert_eq!((dw, dh), (160, 90));
        assert_eq!(drgba.len(), 160 * 90 * 4);

        let pcm = super::extract_audio_stereo_pcm_prism(&mp4_path, 48_000, Some(0.0), Some(0.5))
            .expect("extract audio")
            .expect("pcm");
        assert!(pcm.len() > 10_000, "expected ~24000 stereo frames");

        // Consecutive windowed read reuses audio_seek_pool cleanly.
        let pcm_win2 =
            super::extract_audio_stereo_pcm_prism(&mp4_path, 48_000, Some(0.5), Some(0.5))
                .expect("extract audio window 2")
                .expect("pcm window 2");
        assert!(
            pcm_win2.len() > 10_000,
            "expected ~24000 stereo frames in window 2"
        );
    }

    fn assert_malformed_handled(path: &std::path::Path) {
        let _ = probe_media_prism(path);
        let _ = decode_frame_prism(path, 0.0, Some((64, 64)));
        let _ = super::decode_filmstrip_prism(path, 1.0, 64, 36, 4);
        let _ = super::extract_audio_pcm_prism(path, 48_000);
        let _ = super::detect_scene_changes_prism(path, 0.0, 1.0, 0.3);
    }

    #[test]
    fn prism_backend_rejects_malformed_and_truncated_media_without_panic() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Empty file
        let empty = dir.path().join("empty.mp4");
        std::fs::write(&empty, b"").expect("write empty");
        assert_malformed_handled(&empty);

        // 2. Truncated ftyp + moov MP4 header
        let trunc_mp4 = dir.path().join("truncated_ftyp_moov.mp4");
        let mut trunc_bytes = Vec::new();
        trunc_bytes.extend_from_slice(&20u32.to_be_bytes());
        trunc_bytes.extend_from_slice(b"ftypisom");
        trunc_bytes.extend_from_slice(&[0u8; 8]);
        trunc_bytes.extend_from_slice(&128u32.to_be_bytes());
        trunc_bytes.extend_from_slice(b"moov");
        trunc_bytes.extend_from_slice(b"mvhd");
        std::fs::write(&trunc_mp4, &trunc_bytes).expect("write truncated mp4");
        assert_malformed_handled(&trunc_mp4);

        // 3. Oversized fake 64-bit box length (OOM / integer overflow guard)
        let huge_box_mp4 = dir.path().join("huge_box.mp4");
        let mut huge_bytes = Vec::new();
        huge_bytes.extend_from_slice(&1u32.to_be_bytes()); // extended size marker
        huge_bytes.extend_from_slice(b"ftyp");
        huge_bytes.extend_from_slice(&u64::MAX.to_be_bytes());
        huge_bytes.extend_from_slice(b"isom");
        std::fs::write(&huge_box_mp4, &huge_bytes).expect("write huge box mp4");
        assert_malformed_handled(&huge_box_mp4);

        // 4. Corrupt / truncated MKV EBML header
        let corrupt_mkv = dir.path().join("corrupt.mkv");
        let mkv_bytes: &[u8] = &[
            0x1A, 0x45, 0xDF, 0xA3, // EBML ID
            0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // oversized VINT
            0x42, 0x86, 0x81, 0x01, // EBMLVersion
            0x42, 0x82, 0x88, b'm', b'a', b't', b'r', // truncated DocType
        ];
        std::fs::write(&corrupt_mkv, mkv_bytes).expect("write corrupt mkv");
        assert_malformed_handled(&corrupt_mkv);
    }

    #[test]
    fn prism_backend_reuses_seek_pool_and_recycles_stream_buffers() {
        use media_core::{FrameInfo, TimeBase};
        use media_engine::{ExportConfig, ExportSession};
        use media_video::{PixelFormat, VideoFrame};

        let dir = tempfile::tempdir().expect("tempdir");
        let mp4_path = dir.path().join("seek_pool_test.mp4");

        let mut cfg = ExportConfig::new(32, 32, 30, 1);
        cfg.video.qp = 0;
        cfg.audio = None;
        let mut session = ExportSession::create(&mp4_path, cfg).expect("create export");
        let tb = TimeBase::new(1, 30).expect("tb");
        for i in 0..4_i64 {
            let mut info = FrameInfo::new(tb);
            info.pts = Some(i);
            info.duration = Some(1);
            let vf = VideoFrame::allocate(32, 32, PixelFormat::Yuv420p, info).expect("vf");
            session.push_video(&vf, None).expect("push");
        }
        session.finish(None).expect("finish");

        // Repeated seeks on the same path hit PrismSeekPool cleanly.
        for t in [0.0, 0.06, 0.03, 0.09] {
            let (w, h, rgba) = decode_frame_prism(&mp4_path, t, Some((16, 16)))
                .expect("decode")
                .expect("frame");
            assert_eq!((w, h), (16, 16));
            assert_eq!(rgba.len(), 16 * 16 * 4);
        }

        // Stream forward using FrameBufferPool and recycle delivered frames.
        let pool = crate::FrameBufferPool::new(4);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        let path_str = mp4_path.to_string_lossy().to_string();
        let ok =
            super::stream_forward_prism(&path_str, 0.0, 16, 16, &stop, &tx, &pool).expect("stream");
        assert!(ok);
        drop(tx);

        let mut count = 0usize;
        while let Ok((_, frame)) = rx.recv() {
            pool.recycle_arc(frame);
            count += 1;
        }
        assert!(count >= 1);

        // Second stream pass should hit the recycled buffers in `pool`.
        let (tx2, rx2) = std::sync::mpsc::sync_channel(8);
        let ok2 = super::stream_forward_prism(&path_str, 0.0, 16, 16, &stop, &tx2, &pool)
            .expect("stream pass 2");
        assert!(ok2);
        drop(tx2);
        while let Ok((_, frame)) = rx2.recv() {
            pool.recycle_arc(frame);
        }
        let (_pooled, hits, _misses) = pool.stats();
        assert!(
            hits >= 1,
            "expected FrameBufferPool reuse across streamed frames"
        );
    }

    #[test]
    fn prism_backend_seek_returns_distinct_frames_across_timestamps() {
        use media_core::{FrameInfo, TimeBase};
        use media_engine::{ExportConfig, ExportSession};
        use media_video::{PixelFormat, VideoFrame};

        let dir = tempfile::tempdir().expect("tempdir");
        let mp4_path = dir.path().join("distinct_seek.mp4");

        let mut cfg = ExportConfig::new(32, 32, 10, 1);
        cfg.video.qp = 20;
        cfg.video.keyframe_interval = 5;
        cfg.audio = None;
        let mut session = ExportSession::create(&mp4_path, cfg).expect("create export");
        let tb = TimeBase::new(1, 10).expect("tb");
        for i in 0..10_i64 {
            let mut info = FrameInfo::new(tb);
            info.pts = Some(i);
            info.duration = Some(1);
            let mut vf = VideoFrame::allocate(32, 32, PixelFormat::Yuv420p, info).expect("vf");
            let luma_val = if i < 5 { 24_u8 } else { 220_u8 };
            if let Some(y_plane) = vf.buffer.planes_mut().get_mut(0) {
                y_plane.data_mut().fill(luma_val);
            }
            for plane_idx in 1..=2 {
                if let Some(uv_plane) = vf.buffer.planes_mut().get_mut(plane_idx) {
                    uv_plane.data_mut().fill(128_u8);
                }
            }
            session.push_video(&vf, None).expect("push");
        }
        session.finish(None).expect("finish");

        let (_, _, rgba_early) = decode_frame_prism(&mp4_path, 0.0, Some((16, 16)))
            .expect("decode 0.0")
            .expect("frame 0.0");
        let (_, _, rgba_late) = decode_frame_prism(&mp4_path, 0.7, Some((16, 16)))
            .expect("decode 0.7")
            .expect("frame 0.7");
        assert!(
            rgba_late[0].abs_diff(rgba_early[0]) > 100,
            "expected distinct pixel luma across seek: early={}, late={}",
            rgba_early[0],
            rgba_late[0]
        );
    }
}
