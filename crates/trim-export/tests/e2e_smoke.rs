use media_core::{FrameInfo, TimeBase};
use media_engine::{ExportConfig, ExportSession};
use media_video::{PixelFormat, VideoFrame};
use trim_core::{Clip, MediaItem, MediaType, Project};
use trim_export::{ExportPreset, HardwareAccel, TimelineExporter};
use trim_media::ffmpeg::{ffprobe_cmd, is_ffmpeg_available, is_ffprobe_available};

fn write_native_solid_mp4(
    path: &std::path::Path,
    w: u32,
    h: u32,
    fps: u32,
    frames: i64,
    yuv: [u8; 3],
) {
    let mut cfg = ExportConfig::new(w, h, fps, 1);
    cfg.video.qp = 20;
    cfg.audio = None;
    let mut session = ExportSession::create(path, cfg).expect("create mp4");
    let tb = TimeBase::new(1, fps).expect("tb");
    for i in 0..frames {
        let mut info = FrameInfo::new(tb);
        info.pts = Some(i);
        info.duration = Some(1);
        let mut vf = VideoFrame::allocate(w, h, PixelFormat::Yuv420p, info).expect("vf");
        let planes = vf.buffer.planes_mut();
        planes[0].data_mut().fill(yuv[0]);
        planes[1].data_mut().fill(yuv[1]);
        planes[2].data_mut().fill(yuv[2]);
        session.push_video(&vf, None).expect("push");
    }
    session.finish(None).expect("finish");
}

fn write_native_sine_wav(path: &std::path::Path, sample_rate: u32, duration_secs: f64) {
    let total_samples = (f64::from(sample_rate) * duration_secs).round() as usize;
    let data_bytes = u32::try_from(total_samples * 2).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..total_samples {
        let t = i as f64 / f64::from(sample_rate);
        let s = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 16000.0) as i16;
        out.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, out).expect("write wav");
}

#[test]
fn test_headless_e2e_two_clips_transition_and_audio_smoke() {
    if !is_ffmpeg_available()
        || !is_ffprobe_available()
        || !trim_media::ffmpeg::is_libx264_available()
    {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let v1_path = tmp.path().join("clip1.mp4");
    let v2_path = tmp.path().join("clip2.mp4");
    let a1_path = tmp.path().join("tone.wav");
    let out_path = tmp.path().join("e2e_smoke_out.mp4");

    write_native_solid_mp4(&v1_path, 320, 180, 25, 30, [81, 90, 240]);
    write_native_solid_mp4(&v2_path, 320, 180, 25, 30, [41, 240, 110]);
    write_native_sine_wav(&a1_path, 48_000, 2.0);

    let mut project = Project::default();
    project.settings.width = 320;
    project.settings.height = 180;
    project.settings.fps = 25.0;

    let mut m_v1 = MediaItem::new(&v1_path);
    m_v1.media_type = MediaType::Video;
    m_v1.duration = 1.2;
    m_v1.width = 320;
    m_v1.height = 180;
    m_v1.fps = 25.0;
    m_v1.video_codec = "h264".into();

    let mut m_v2 = MediaItem::new(&v2_path);
    m_v2.media_type = MediaType::Video;
    m_v2.duration = 1.2;
    m_v2.width = 320;
    m_v2.height = 180;
    m_v2.fps = 25.0;
    m_v2.video_codec = "h264".into();

    let mut m_a1 = MediaItem::new(&a1_path);
    m_a1.media_type = MediaType::Audio;
    m_a1.duration = 2.0;
    m_a1.audio_channels = 1;
    m_a1.audio_sample_rate = 48000;
    m_a1.audio_codec = "pcm_s16le".into();

    let (v1_id, v2_id, a1_id) = (m_v1.id.clone(), m_v2.id.clone(), m_a1.id.clone());
    project.add_media(m_v1);
    project.add_media(m_v2);
    project.add_media(m_a1);

    let mut c1 = Clip::new(&v1_id, 0.0, 1.0);
    c1.transition_out = Some("crossfade".to_string());
    c1.fade_out = 0.25;

    let mut c2 = Clip::new(&v2_id, 1.0, 2.0);
    c2.transition_in = Some("crossfade".to_string());
    c2.fade_in = 0.25;

    let a1 = Clip::new(&a1_id, 0.0, 2.0);

    project.timeline.tracks[0].add_clip(c1);
    project.timeline.tracks[0].add_clip(c2);
    project
        .timeline
        .get_audio_tracks_mut()
        .into_iter()
        .next()
        .expect("audio track")
        .add_clip(a1);

    let preset = ExportPreset {
        width: Some(320),
        height: Some(180),
        fps: Some(25.0),
        preset: "ultrafast".into(),
        hw_accel: HardwareAccel::Cpu,
        ..ExportPreset::default()
    };

    let (cmd, _dur) = TimelineExporter::build_export_pipeline(
        &project,
        &preset,
        out_path.to_str().expect("utf8 path"),
    )
    .expect("build export pipeline");
    let out = trim_media::create_command(&cmd[0])
        .args(&cmd[1..])
        .output()
        .expect("run ffmpeg export");
    assert!(
        out.status.success(),
        "FFmpeg E2E smoke export failed:\ncmd: {:?}\n{}",
        cmd,
        String::from_utf8_lossy(&out.stderr)
    );

    let probe = ffprobe_cmd()
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,width,height",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&out_path)
        .output()
        .expect("ffprobe execution");
    assert!(probe.status.success(), "ffprobe failed");

    let text = String::from_utf8_lossy(&probe.stdout);
    let video_count = text.lines().filter(|l| *l == "codec_type=video").count();
    let audio_count = text.lines().filter(|l| *l == "codec_type=audio").count();
    assert_eq!(video_count, 1, "expected 1 video stream, got:\n{text}");
    assert_eq!(audio_count, 1, "expected 1 audio stream, got:\n{text}");
    assert!(text.contains("width=320"), "expected width=320:\n{text}");
    assert!(text.contains("height=180"), "expected height=180:\n{text}");

    let dur: f64 = text
        .lines()
        .find_map(|l| l.strip_prefix("duration="))
        .expect("duration line")
        .trim()
        .parse()
        .expect("duration f64");
    let one_frame = 1.0 / 25.0;
    assert!(
        (dur - 2.0).abs() <= one_frame + 0.02,
        "expected ~2.0s duration (±1 frame), got {dur}s"
    );
}
