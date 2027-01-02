//! Local offline speech-to-text transcription engine using Whisper.
//!
//! Searches for local Whisper binaries (`whisper-cli`, `whisper.cpp`, `main`, `whisper`),
//! extracts 16kHz mono audio from media files via FFmpeg, runs local transcription,
//! and parses generated timestamps into timeline subtitle entries.

use std::path::{Path, PathBuf};
use std::process::Command;
use trim_core::subtitles::{parse_srt, SubtitleEntry};

/// Metadata for a downloadable `whisper.cpp` GGML model file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WhisperModelSpec {
    pub id: &'static str,
    pub filename: &'static str,
    pub label: &'static str,
    pub approx_mb: u32,
    pub url: &'static str,
}

/// Official `ggerganov/whisper.cpp` GGML models supported by the in-app downloader.
pub const WHISPER_MODELS: &[WhisperModelSpec] = &[
    WhisperModelSpec {
        id: "tiny",
        filename: "ggml-tiny.bin",
        label: "Tiny (~75 MB - En Hızlı)",
        approx_mb: 75,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.bin",
    },
    WhisperModelSpec {
        id: "base",
        filename: "ggml-base.bin",
        label: "Base (~142 MB - Önerilen)",
        approx_mb: 142,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin",
    },
    WhisperModelSpec {
        id: "small",
        filename: "ggml-small.bin",
        label: "Small (~466 MB - Dengeli)",
        approx_mb: 466,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin",
    },
    WhisperModelSpec {
        id: "medium",
        filename: "ggml-medium.bin",
        label: "Medium (~1.5 GB - Yüksek Kalite)",
        approx_mb: 1533,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium.bin",
    },
];

/// Returns the persistent local directory where downloaded `whisper.cpp` models are stored.
pub fn whisper_models_dir() -> PathBuf {
    trim_core::paths::data_dir().join("whisper_models")
}

/// Looks up a model specification by its short ID (`tiny`, `base`, `small`, `medium`).
pub fn whisper_model_spec(model_name: &str) -> Option<&'static WhisperModelSpec> {
    WHISPER_MODELS.iter().find(|m| m.id == model_name)
}

/// Returns the local path to a downloaded model if it exists and looks non-empty.
pub fn resolve_whisper_model_path(model_name: &str) -> Option<PathBuf> {
    let spec = whisper_model_spec(model_name)?;
    let path = whisper_models_dir().join(spec.filename);
    let len = std::fs::metadata(&path).ok()?.len();
    if len >= 1024 * 1024 {
        Some(path)
    } else {
        None
    }
}

/// Downloads a `whisper.cpp` GGML model into [`whisper_models_dir`] atomically via `curl`.
pub fn download_whisper_model(model_name: &str) -> Result<PathBuf, String> {
    let spec = whisper_model_spec(model_name)
        .ok_or_else(|| format!("Bilinmeyen Whisper modeli: {model_name}"))?;
    let dir = whisper_models_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Whisper model klasörü oluşturulamadı: {e}"))?;

    let final_path = dir.join(spec.filename);
    if resolve_whisper_model_path(model_name).is_some() {
        return Ok(final_path);
    }

    let part_path = dir.join(format!("{}.part", spec.filename));
    let mut cmd = Command::new("curl");
    crate::ffmpeg::apply_no_window(&mut cmd);
    cmd.args(["-fSL", "--retry", "2", "--max-time", "600", "-o"])
        .arg(&part_path)
        .arg(spec.url);

    let output = crate::ffmpeg::run_command_bounded(
        &mut cmd,
        1024 * 1024,
        std::time::Duration::from_secs(620),
    )
    .map_err(|e| {
        let _ = std::fs::remove_file(&part_path);
        format!("Model indirilemedi (curl bulunamadı veya başarısız): {e}")
    })?;

    if !output.status.success() {
        let _ = std::fs::remove_file(&part_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Model indirme hatası: {}", stderr.trim()));
    }

    let size = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
    if size < 1024 * 1024 {
        let _ = std::fs::remove_file(&part_path);
        return Err("İndirilen model dosyası eksik veya bozuk görünüyor".to_string());
    }

    std::fs::rename(&part_path, &final_path).map_err(|e| {
        let _ = std::fs::remove_file(&part_path);
        format!("Model dosyası kaydedilemedi: {e}")
    })?;

    Ok(final_path)
}

/// Detects available local Whisper executables on the system or next to `trim`.
pub fn find_whisper_executable() -> Option<PathBuf> {
    // 1. Check directory next to the running trim executable
    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            let candidates = if cfg!(windows) {
                vec![
                    "whisper-cli.exe",
                    "whisper.exe",
                    "main.exe",
                    "whisper-cpp.exe",
                ]
            } else {
                vec!["whisper-cli", "whisper.cpp", "main", "whisper"]
            };

            for candidate in candidates {
                let candidate_path = exe_dir.join(candidate);
                if candidate_path.is_file() {
                    return Some(candidate_path);
                }
            }
        }
    }

    // 2. Check system PATH
    let path_names = if cfg!(windows) {
        &["whisper-cli.exe", "whisper.exe", "whisper-cpp.exe"][..]
    } else {
        &["whisper-cli", "whisper.cpp", "whisper"][..]
    };

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in path_names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// Extracts a clean 16kHz mono WAV file optimized for Whisper speech-to-text inference.
pub fn extract_audio_for_whisper(media_path: &Path, output_wav: &Path) -> Result<(), String> {
    if let Ok(true) = crate::prism_backend::extract_wav_for_whisper_prism(media_path, output_wav) {
        log::info!(
            "prisM. Engine: extracted 16kHz mono WAV for Whisper -> {}",
            output_wav.display()
        );
        return Ok(());
    }

    let mut cmd = crate::ffmpeg::ffmpeg_cmd();
    cmd.args([
        "-y",
        "-v",
        "error",
        "-ignore_unknown",
        "-protocol_whitelist",
        "file",
    ]);
    if let Some(info) = crate::analyzer::detect_forced_pcm_input_codec(media_path) {
        cmd.args(["-c:a", info.codec]);
    }
    cmd.arg("-i")
        .arg(media_path)
        .arg("-vn")
        .arg("-ar")
        .arg("16000")
        .arg("-ac")
        .arg("1")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg(output_wav);

    let status = cmd
        .status()
        .map_err(|e| format!("FFmpeg ses ayıklama hatası: {}", e))?;
    if !status.success() {
        return Err("FFmpeg 16kHz mono ses ayıklama başarısız oldu".to_string());
    }

    Ok(())
}

/// Executes local Whisper inference and parses the generated SRT subtitles.
pub fn run_whisper_transcription(
    whisper_bin: &Path,
    audio_wav: &Path,
    model_path: &str,
    language: Option<&str>,
) -> Result<Vec<SubtitleEntry>, String> {
    let temp_dir = tempfile::TempDir::new()
        .map_err(|e| format!("Geçici transkripsiyon klasörü oluşturulamadı: {}", e))?;

    let out_prefix = temp_dir.path().join("whisper_out");
    let expected_srt = temp_dir.path().join("whisper_out.srt");

    let bin_name = whisper_bin
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    let mut cmd = Command::new(whisper_bin);
    crate::ffmpeg::apply_no_window(&mut cmd);

    if bin_name.contains("cli")
        || bin_name.contains("cpp")
        || bin_name == "main"
        || bin_name == "main.exe"
    {
        // whisper.cpp / whisper-cli syntax:
        // whisper-cli -m <model> -f <audio.wav> --output-srt -of <out_prefix> -l <lang>
        cmd.arg("-m").arg(model_path);
        cmd.arg("-f").arg(audio_wav);
        cmd.arg("--output-srt");
        cmd.arg("-of").arg(&out_prefix);
        if let Some(lang) = language {
            if !lang.is_empty() && lang != "auto" {
                cmd.arg("-l").arg(lang);
            }
        }
    } else {
        // Python openai-whisper syntax:
        // whisper --model <model> --output_format srt --output_dir <dir> -- <audio.wav>
        cmd.arg("--model").arg(model_path);
        cmd.arg("--output_format").arg("srt");
        cmd.arg("--output_dir").arg(temp_dir.path());
        if let Some(lang) = language {
            if !lang.is_empty() && lang != "auto" {
                cmd.arg("--language").arg(lang);
            }
        }
        cmd.arg("--").arg(audio_wav);
    }

    let output = crate::ffmpeg::run_command_bounded(
        &mut cmd,
        16 * 1024 * 1024,
        std::time::Duration::from_secs(300),
    )
    .map_err(|e| format!("Whisper çalıştırılamadı: {}", e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Whisper işlem hatası: {}", stderr));
    }

    // Try reading expected_srt or any .srt file in the temp output folder
    let srt_content = if expected_srt.is_file() {
        std::fs::read_to_string(&expected_srt).map_err(|e| format!("SRT okunamadı: {}", e))?
    } else {
        // Fallback: search directory for first generated .srt
        let mut found = None;
        if let Ok(entries) = std::fs::read_dir(temp_dir.path()) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "srt") {
                    found = Some(std::fs::read_to_string(entry.path()).map_err(|e| e.to_string())?);
                    break;
                }
            }
        }
        found.ok_or_else(|| "Whisper tarafından SRT dosyası üretilemedi".to_string())?
    };

    let entries =
        parse_srt(&srt_content).map_err(|e| format!("Altyazı ayrıştırma hatası: {}", e))?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_whisper_srt_output() {
        let fake_whisper_srt = r#"1
00:00:01,000 --> 00:00:03,500
Merhaba triM kullanıcıları, bugün video kurguluyoruz.

2
00:00:03,800 --> 00:00:06,200
Yerel whisper ile yapay zeka altyazıları hazır.
"#;

        let entries = parse_srt(fake_whisper_srt).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].index, 1);
        assert!((entries[0].start_time - 1.0).abs() < 1e-4);
        assert!((entries[0].end_time - 3.5).abs() < 1e-4);
        assert_eq!(
            entries[0].text,
            "Merhaba triM kullanıcıları, bugün video kurguluyoruz."
        );

        assert_eq!(entries[1].index, 2);
        assert!((entries[1].start_time - 3.8).abs() < 1e-4);
        assert_eq!(
            entries[1].text,
            "Yerel whisper ile yapay zeka altyazıları hazır."
        );
    }

    #[test]
    fn test_whisper_model_specs_and_unknown_rejection() {
        assert!(whisper_model_spec("base").is_some());
        assert!(whisper_model_spec("tiny").is_some());
        assert!(whisper_model_spec("nonexistent_model").is_none());
        let err = download_whisper_model("nonexistent_model").unwrap_err();
        assert!(err.contains("Bilinmeyen Whisper modeli"));
    }
}
