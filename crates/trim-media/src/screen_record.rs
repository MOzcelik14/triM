//! Live screen and webcam recorder with native-first capture backends.
//!
//! Captures screen, webcam, and audio without needing external software like OBS.
//! Automatically resolves platform capture devices:
//! - Linux Wayland: `wl-screenrec` / `wf-recorder` (native, zero FFmpeg)
//! - Linux X11 / V4L2 fallback: `x11grab` / `pulse` / `v4l2` via FFmpeg
//! - Windows: `gdigrab` / `dshow`
//! - macOS: `avfoundation`

use crate::ffmpeg::ChildGuard;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopMode {
    StdinQ,
    #[cfg(target_os = "linux")]
    SigInt,
}

#[cfg(target_os = "linux")]
fn command_exists(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(name).is_file())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureSource {
    #[default]
    ScreenAndMic,
    ScreenOnly,
    WebcamOnly,
}

impl CaptureSource {
    pub const ALL: &'static [Self] = &[Self::ScreenAndMic, Self::ScreenOnly, Self::WebcamOnly];

    pub fn label(&self) -> &'static str {
        match self {
            Self::ScreenAndMic => "⊞ Ekran + Mikrofon",
            Self::ScreenOnly => "⊞ Sadece Ekran (Sessiz)",
            Self::WebcamOnly => "● Sadece Web Kamerası",
        }
    }
}

/// Active live screen / webcam recording session.
pub struct ScreenRecorder {
    child: Option<ChildGuard>,
    output_path: PathBuf,
    start_time: Instant,
    source: CaptureSource,
    stop_mode: StopMode,
}

impl ScreenRecorder {
    /// Starts recording from selected source into `output_path`.
    pub fn start<P: AsRef<Path>>(output_path: P, source: CaptureSource) -> Result<Self, String> {
        let out = output_path.as_ref().to_path_buf();
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let out_str = out.to_string_lossy().to_string();

        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut stop_mode = StopMode::StdinQ;
        let mut cmd = if cfg!(target_os = "linux") {
            #[cfg(target_os = "linux")]
            let native_cmd = {
                let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
                    || std::env::var("XDG_SESSION_TYPE")
                        .is_ok_and(|v| v.eq_ignore_ascii_case("wayland"));
                if is_wayland && source != CaptureSource::WebcamOnly {
                    if command_exists("wl-screenrec") {
                        let mut c = Command::new("wl-screenrec");
                        c.args(["-f", &out_str]);
                        if source == CaptureSource::ScreenAndMic {
                            c.arg("--audio");
                        }
                        stop_mode = StopMode::SigInt;
                        Some(c)
                    } else if command_exists("wf-recorder") {
                        let mut c = Command::new("wf-recorder");
                        c.args(["-f", &out_str]);
                        if source == CaptureSource::ScreenAndMic {
                            c.arg("-a");
                        }
                        stop_mode = StopMode::SigInt;
                        Some(c)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            #[cfg(not(target_os = "linux"))]
            let native_cmd: Option<Command> = None;

            if let Some(c) = native_cmd {
                c
            } else {
                crate::ffmpeg::ffmpeg_cmd()
            }
        } else {
            crate::ffmpeg::ffmpeg_cmd()
        };

        let using_ffmpeg = stop_mode == StopMode::StdinQ;
        if using_ffmpeg {
            cmd.arg("-y");
            cmd.arg("-v").arg("error");

            // Configure input capture devices per platform and source
            if cfg!(target_os = "windows") {
                match source {
                    CaptureSource::ScreenOnly => {
                        cmd.args(["-f", "gdigrab", "-framerate", "30", "-i", "desktop"]);
                    }
                    CaptureSource::ScreenAndMic => {
                        let (_, audio_devs) = crate::ffmpeg::list_dshow_devices();
                        let first_audio = audio_devs.first().ok_or_else(|| {
                            "Windows DirectShow mikrofon aygıtı bulunamadı.".to_string()
                        })?;
                        let spec = format!("audio={}", first_audio.replace(':', "\\:"));
                        cmd.args(["-f", "gdigrab", "-framerate", "30", "-i", "desktop"]);
                        cmd.args(["-f", "dshow", "-i", &spec]);
                    }
                    CaptureSource::WebcamOnly => {
                        let (video_devs, audio_devs) = crate::ffmpeg::list_dshow_devices();
                        let v = video_devs.first().ok_or_else(|| {
                            "Windows DirectShow kamera aygıtı bulunamadı.".to_string()
                        })?;
                        let v_esc = v.replace(':', "\\:");
                        let spec = if let Some(a) = audio_devs.first() {
                            format!("video={v_esc}:audio={}", a.replace(':', "\\:"))
                        } else {
                            format!("video={v_esc}")
                        };
                        cmd.args(["-f", "dshow", "-i", &spec]);
                    }
                }
            } else if cfg!(target_os = "macos") {
                match source {
                    CaptureSource::ScreenOnly => {
                        cmd.args(["-f", "avfoundation", "-framerate", "30", "-i", "1:none"]);
                    }
                    CaptureSource::ScreenAndMic => {
                        cmd.args(["-f", "avfoundation", "-framerate", "30", "-i", "1:0"]);
                    }
                    CaptureSource::WebcamOnly => {
                        cmd.args(["-f", "avfoundation", "-framerate", "30", "-i", "0:0"]);
                    }
                }
            } else {
                // Linux: x11grab + pulse / v4l2 (warn clearly on pure Wayland sessions)
                let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
                    || std::env::var("XDG_SESSION_TYPE")
                        .is_ok_and(|v| v.eq_ignore_ascii_case("wayland"));
                let display = std::env::var("DISPLAY").unwrap_or_default();
                if is_wayland && display.is_empty() && source != CaptureSource::WebcamOnly {
                    return Err(
                        "Saf Wayland oturumunda ekran kaydı için wl-screenrec veya wf-recorder kurulu değil (x11grab desteklenmiyor)."
                            .to_string(),
                    );
                }
                let eff_display = if display.is_empty() {
                    ":0.0".to_string()
                } else {
                    display
                };
                match source {
                    CaptureSource::ScreenOnly => {
                        cmd.args(["-f", "x11grab", "-framerate", "30", "-i", &eff_display]);
                    }
                    CaptureSource::ScreenAndMic => {
                        cmd.args(["-f", "x11grab", "-framerate", "30", "-i", &eff_display]);
                        cmd.args(["-f", "pulse", "-i", "default"]);
                    }
                    CaptureSource::WebcamOnly => {
                        cmd.args(["-f", "v4l2", "-framerate", "30", "-i", "/dev/video0"]);
                        cmd.args(["-f", "pulse", "-i", "default"]);
                    }
                }
            }

            // Fast video encoding settings for low latency desktop recording
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "23",
                "-pix_fmt",
                "yuv420p",
            ]);

            if source != CaptureSource::ScreenOnly {
                cmd.args(["-c:a", "aac", "-b:a", "192k"]);
            }

            cmd.arg(&out_str);
        }

        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::piped());

        match ChildGuard::spawn(&mut cmd) {
            Ok(mut child) => {
                std::thread::sleep(std::time::Duration::from_millis(200));
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(format!("Ekran kaydı başlatılırken sonlandı ({status})"));
                }
                crate::ffmpeg::drain_stderr(child.take_stderr(), "trim-screenrecord-stderr");
                Ok(Self {
                    child: Some(child),
                    output_path: out,
                    start_time: Instant::now(),
                    source,
                    stop_mode,
                })
            }
            Err(e) => Err(format!("Ekran kaydı başlatılamadı: {}", e)),
        }
    }

    pub fn is_recording(&mut self) -> bool {
        if let Some(ref mut c) = self.child {
            matches!(c.try_wait(), Ok(None))
        } else {
            false
        }
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.start_time.elapsed().as_secs_f64()
    }

    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    pub fn source(&self) -> CaptureSource {
        self.source
    }

    /// Stops recording gracefully via stdin/SIGINT signal and finalizes the MP4 file.
    pub fn stop(&mut self) -> Result<f64, String> {
        let elapsed = self.elapsed_seconds();
        if let Some(mut c) = self.child.take() {
            match self.stop_mode {
                StopMode::StdinQ => {
                    if let Some(mut stdin) = c.take_stdin() {
                        let _ = stdin.write_all(b"q\n");
                        let _ = stdin.flush();
                    }
                }
                #[cfg(target_os = "linux")]
                StopMode::SigInt => {
                    if let Some(pid) = c.id() {
                        let _ = Command::new("kill")
                            .args(["-INT", &pid.to_string()])
                            .status();
                    }
                }
            }

            let start = Instant::now();
            let mut exited = false;
            while start.elapsed().as_millis() < 2000 {
                if let Ok(Some(_)) = c.try_wait() {
                    exited = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }

            if !exited {
                let _ = c.kill();
                let _ = c.wait();
            }
        }

        Ok(elapsed)
    }
}

impl Drop for ScreenRecorder {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            if let Some(mut stdin) = c.take_stdin() {
                use std::io::Write;
                let _ = stdin.write_all(b"q\n");
                let _ = stdin.flush();
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            let mut exited = false;
            while std::time::Instant::now() < deadline {
                if let Ok(Some(_)) = c.try_wait() {
                    exited = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if !exited {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn test_screen_recorder_drop_leaves_no_process() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("60").stdin(Stdio::piped());
        let guard = ChildGuard::spawn(&mut cmd).expect("spawn sleep");
        let pid = guard.id().expect("pid");
        let recorder = ScreenRecorder {
            child: Some(guard),
            output_path: std::env::temp_dir().join("trim_sr_drop_test.mp4"),
            start_time: Instant::now(),
            source: CaptureSource::ScreenOnly,
            stop_mode: StopMode::StdinQ,
        };
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        drop(recorder);
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "recorder drop must reap its child"
        );
    }
}
