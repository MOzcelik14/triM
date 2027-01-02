//! Media probing, thumbnail generation, waveform extraction, and audio/video mixing.

pub mod analyzer;
pub mod audio;
pub mod auto_reframe;
pub mod beat_detect;
pub mod dsp;
pub mod ffmpeg;
pub mod frame_pool;
pub mod prism_backend;
pub mod proxy;
pub mod scene_detect;
pub mod screen_record;
pub mod silence_detect;
pub mod soundscape;
pub mod thumbnail;
pub mod transcribe;
pub mod video;
pub mod voiceover;
pub mod waveform;

pub use analyzer::{
    detect_forced_pcm_input_codec, inspect_mp4_pcm_atoms, FFprobeAnalyzer, ForcedPcmInputInfo,
    ProbeError,
};
pub use audio::{AudioMixer, AudioStreamPlayer, SAMPLE_RATE};
pub use auto_reframe::{
    analyze_auto_reframe, estimate_subject_center_x, smooth_reframe_centers, ReframeKeyframe,
};
pub use beat_detect::{detect_beats_from_mono_pcm, detect_beats_in_file, BeatAnalysisResult};
pub use dsp::LookaheadLimiter;
pub use ffmpeg::{
    apply_no_window, create_command, detect_available_encoders, detect_vaapi_device,
    executable_filename, ffmpeg_cmd, ffplay_cmd, ffprobe_cmd, is_ffmpeg_available,
    is_ffprobe_available, refresh_ffmpeg_availability, resolve_binary_path, AvailableEncoders,
    ChildGuard, CREATE_NO_WINDOW,
};
pub use frame_pool::FrameBufferPool;
pub use proxy::{default_proxy_path_for, generate_proxy, generate_proxy_cancellable};
pub use scene_detect::{detect_scene_changes, parse_scene_cut_timestamps};
pub use screen_record::{CaptureSource, ScreenRecorder};
pub use silence_detect::{
    calculate_speech_intervals, detect_silence_regions, parse_silence_timestamps,
};
pub use soundscape::{synthesize_soundscape_wav, SoundscapePreset};
pub use thumbnail::ThumbnailGenerator;
pub use transcribe::{
    download_whisper_model, extract_audio_for_whisper, find_whisper_executable,
    resolve_whisper_model_path, run_whisper_transcription, whisper_model_spec, whisper_models_dir,
    WhisperModelSpec, WHISPER_MODELS,
};
pub use video::{
    calculate_preview_size, decode_frame_raw, decode_frame_raw_sized, generate_title_image,
    parse_cube_lut_file, parse_cube_lut_str, AsyncFrameDecoder, CompositorLayer, CubeLut3D,
    PlaybackStreamer, VideoEngine, VideoFrameDecoder, Yuv420pPlanes,
};
pub use voiceover::VoiceoverRecorder;
pub use waveform::WaveformGenerator;
