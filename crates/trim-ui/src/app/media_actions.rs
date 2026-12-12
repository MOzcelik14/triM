//! Media pool ingestion, 720p proxy generation, voiceover recording, and smart AI/video cuts.

use crate::app::{ActiveVoiceover, TrimApp};
use crate::file_dialog::{FileDialogConfig, FileDialogRequest};
use egui::{ColorImage, TextureOptions};
use trim_commands::{AddClipCommand, Command, MacroCommand, MoveMultipleClipsCommand};
use trim_core::clip::Clip;
use trim_core::media::MediaType;
use trim_media::FFprobeAnalyzer;

impl TrimApp {
    pub fn toggle_proxy(&mut self) {
        self.media.use_proxies = !self.media.use_proxies;
        self.media.video_engine.use_proxies = self.media.use_proxies;
        self.media.video_engine.clear_cache();
        self.media.last_rendered_dirty = true;
        let state_str = if self.media.use_proxies {
            "AÇIK (720p H.264)"
        } else {
            "KAPALI (Orijinal 4K/UHD)"
        };
        self.status_message = match self.lang() {
            crate::i18n::Language::Turkish => {
                format!("⚡ Akıllı Proxy Önizleme: {}", state_str)
            }
            crate::i18n::Language::English => {
                format!("⚡ Smart Proxy Preview: {}", state_str)
            }
        };
    }

    pub fn generate_proxy_for_media(&mut self, media_id: &str) {
        let media = match self.project.get_media(media_id) {
            Some(m) => m,
            None => return,
        };
        if media.media_type != MediaType::Video {
            self.set_status(
                "Proxy yalnızca video medyaları için oluşturulabilir.",
                "Proxy can only be generated for video media.",
            );
            return;
        }

        let src = std::path::PathBuf::from(&media.file_path);
        let out = trim_media::default_proxy_path_for(&src);

        if out.exists() {
            if let Some(m) = self.project.get_media_mut(media_id) {
                m.proxy_path = Some(out.to_string_lossy().to_string());
            }
            self.status_message = match self.lang() {
                crate::i18n::Language::Turkish => format!(
                    "⚡ Proxy zaten mevcut: {}",
                    out.file_name()
                        .map(|n| n.to_string_lossy())
                        .unwrap_or_default()
                ),
                crate::i18n::Language::English => format!(
                    "⚡ Proxy already exists: {}",
                    out.file_name()
                        .map(|n| n.to_string_lossy())
                        .unwrap_or_default()
                ),
            };
            return;
        }

        if self
            .bg_tasks
            .proxy_generating_ids
            .iter()
            .any(|id| id == media_id)
        {
            return;
        }
        if self.bg_tasks.proxy_generating_ids.is_empty() {
            self.bg_tasks
                .proxy_cancel_flag
                .store(false, std::sync::atomic::Ordering::Release);
        }
        let m_id = media_id.to_string();
        self.bg_tasks.proxy_generating_ids.push(m_id.clone());
        let tx = self.bg_tasks.proxy_tx.clone();
        let cancel_flag = self.bg_tasks.proxy_cancel_flag.clone();

        std::thread::spawn(move || {
            let res = trim_media::generate_proxy_cancellable(&src, &out, &cancel_flag);
            let payload = res.map(|_| out.to_string_lossy().to_string());
            let _ = tx.send((m_id, payload));
        });

        self.set_status(
            "⚡ 720p Proxy arka planda oluşturuluyor...",
            "⚡ Generating 720p Proxy in background...",
        );
    }

    pub fn start_voiceover(&mut self, track_id: String) {
        if let Some(t) = self.project.timeline.get_track_by_id(&track_id) {
            if t.locked {
                self.set_status(
                    "Kilitli kanala ses kaydı yapılamaz.",
                    "Cannot record audio onto a locked track.",
                );
                return;
            }
        }

        let vo_dir = trim_core::paths::cache_dir().join("voiceovers");
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let wav_path = vo_dir.join(format!("voiceover_{}.wav", timestamp));

        match trim_media::VoiceoverRecorder::start(&wav_path) {
            Ok(rec) => {
                let start_time = self.playback.current_time;
                self.media.active_voiceover = Some(ActiveVoiceover {
                    track_id,
                    start_timeline_time: start_time,
                    recorder: rec,
                });
                self.play();
                self.set_status(
                    "🔴 Canlı seslendirme kaydediliyor... Durdurmak için [⏹] veya Boşluk tuşuna basın.",
                    "🔴 Recording live voiceover... Press [⏹] or Space to stop.",
                );
            }
            Err(e) => {
                self.status_message = match self.lang() {
                    crate::i18n::Language::Turkish => {
                        format!("Ses kaydı başlatılamadı: {}", e)
                    }
                    crate::i18n::Language::English => {
                        format!("Failed to start audio recording: {}", e)
                    }
                };
            }
        }
    }

    pub fn finish_voiceover(&mut self) {
        let mut vo = match self.media.active_voiceover.take() {
            Some(v) => v,
            None => return,
        };

        match vo.recorder.stop() {
            Ok(dur) => {
                let p_str = vo.recorder.output_path().to_string_lossy().to_string();
                let mut media_item = trim_core::media::MediaItem::new(&p_str);
                media_item.media_type = MediaType::Audio;
                media_item.duration = dur;
                media_item.name = format!("Ses Kaydı ({:.1}s)", dur);
                let media_id = media_item.id.clone();
                self.project.add_media(media_item);

                let mut clip = Clip::new(
                    &media_id,
                    vo.start_timeline_time,
                    vo.start_timeline_time + dur,
                );
                clip.name = "Seslendirme Kaydı".to_string();

                let cmd = Box::new(AddClipCommand::new(vo.track_id.clone(), clip));
                let _ = self.undo_stack.push(cmd, &mut self.project.timeline);
                self.project.mark_dirty();
                self.status_message = match self.lang() {
                    crate::i18n::Language::Turkish => format!(
                        "🎤 Seslendirme başarıyla kaydedildi ({:.1}s) ve kanala eklendi!",
                        dur
                    ),
                    crate::i18n::Language::English => {
                        format!("🎤 Voiceover recorded ({:.1}s) and added to track!", dur)
                    }
                };
            }
            Err(e) => {
                self.status_message = match self.lang() {
                    crate::i18n::Language::Turkish => {
                        format!("Ses kaydı kaydedilemedi: {}", e)
                    }
                    crate::i18n::Language::English => {
                        format!("Failed to save voiceover: {}", e)
                    }
                };
            }
        }
    }

    pub fn finish_import_media_item(
        &mut self,
        mut item: trim_core::MediaItem,
        bin_id: Option<String>,
    ) {
        let name = item.name.clone();
        let file_path = item.file_path.clone();
        let has_audio = item.has_audio();
        let m_id = item.id.clone();

        let has_any_video_media = self
            .project
            .media_pool
            .values()
            .any(|m| m.media_type == MediaType::Video);
        let timeline_empty = self
            .project
            .timeline
            .tracks
            .iter()
            .all(|t| t.clips.is_empty());

        if !has_any_video_media
            && timeline_empty
            && item.media_type == MediaType::Video
            && item.width > 0
            && item.height > 0
            && self.project.timeline.width == 1920
            && self.project.timeline.height == 1080
        {
            self.project.set_resolution(item.width, item.height);
            if item.fps > 1.0 {
                self.project.set_fps(item.fps);
            }
        }

        let is_video = item.media_type == MediaType::Video;
        item.bin_id = bin_id;
        self.project.add_media(item);
        if has_audio {
            self.playback.audio_mixer.preload_audio_async(&file_path);
        }
        // Automatically set as active in Source Monitor
        self.monitor.source_state.media_id = Some(m_id.clone());
        self.monitor.source_state.current_time = 0.0;
        self.monitor.source_state.mark_in = None;
        self.monitor.source_state.mark_out = None;
        self.monitor.source_state.last_decoded_time = None;
        if is_video && self.preferences.auto_generate_proxies {
            self.generate_proxy_for_media(&m_id);
            self.status_message = match self.lang() {
                crate::i18n::Language::Turkish => format!(
                    "Medya içe aktarıldı ve otomatik 720p Proxy başlatıldı: {}",
                    name
                ),
                crate::i18n::Language::English => {
                    format!("Media imported and auto 720p Proxy started: {}", name)
                }
            };
        } else {
            self.status_message = match self.lang() {
                crate::i18n::Language::Turkish => format!("Medya içe aktarıldı: {}", name),
                crate::i18n::Language::English => format!("Media imported: {}", name),
            };
        }
    }

    pub fn import_media_file<P: AsRef<std::path::Path>>(&mut self, path: P) {
        let p = path.as_ref().to_path_buf();
        let tx = self.bg_tasks.tx.clone();
        let bin_id = self.media.media_bin_current_bin.clone();
        self.status_message = match self.lang() {
            crate::i18n::Language::Turkish => format!("Medya analiz ediliyor: {}", p.display()),
            crate::i18n::Language::English => format!("Analyzing media: {}", p.display()),
        };
        std::thread::spawn(move || {
            let res = FFprobeAnalyzer::analyze(&p).map_err(|e| e.to_string());
            let _ = tx.send(crate::app::BackgroundTaskMsg::MediaAnalyzed {
                bin_id,
                result: res,
            });
        });
    }

    pub fn import_media_path<P: AsRef<std::path::Path>>(&mut self, path: P) {
        let p = path.as_ref().to_path_buf();
        if p.is_dir() {
            let tx = self.bg_tasks.tx.clone();
            let bin_id = self.media.media_bin_current_bin.clone();
            self.status_message = match self.lang() {
                crate::i18n::Language::Turkish => format!("Klasör taranıyor: {}", p.display()),
                crate::i18n::Language::English => format!("Scanning folder: {}", p.display()),
            };
            std::thread::spawn(move || {
                let mut files = Vec::new();
                collect_media_files_recursive(&p, 0, &mut files);
                files.sort();
                for f in files {
                    let res = FFprobeAnalyzer::analyze(&f).map_err(|e| e.to_string());
                    let _ = tx.send(crate::app::BackgroundTaskMsg::MediaAnalyzed {
                        bin_id: bin_id.clone(),
                        result: res,
                    });
                }
            });
        } else if p.is_file() {
            self.import_media_file(p);
        }
    }
}

fn collect_media_files_recursive(
    dir: &std::path::Path,
    depth: usize,
    out: &mut Vec<std::path::PathBuf>,
) {
    if depth > 6 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    const SUPPORTED_EXTS: &[&str] = &[
        "mp4", "mov", "mkv", "webm", "m4v", "avi", "ts", "mts", "m2ts", "mp3", "wav", "aac",
        "flac", "ogg", "m4a", "png", "jpg", "jpeg", "webp", "bmp", "tiff", "gif",
    ];
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_media_files_recursive(&path, depth + 1, out);
        } else if path.is_file() {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if SUPPORTED_EXTS.iter().any(|&s| s.eq_ignore_ascii_case(ext)) {
                    out.push(path);
                }
            }
        }
    }
}

pub fn parse_dropped_paths(file: &egui::DroppedFile) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = &file.path {
        paths.push(p.clone());
    }
    if paths.is_empty() {
        if !file.name.is_empty() {
            if let Some(p) = uri_or_str_to_path(&file.name) {
                paths.push(p);
            }
        }
        if let Some(bytes) = &file.bytes {
            if let Ok(text) = std::str::from_utf8(bytes) {
                for line in text.lines() {
                    let line = line.trim();
                    if !line.is_empty() {
                        if let Some(p) = uri_or_str_to_path(line) {
                            paths.push(p);
                        }
                    }
                }
            }
        }
    }
    paths
}

fn percent_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let mut iter = s.bytes();
    while let Some(b) = iter.next() {
        if b == b'%' {
            let h1 = iter.next();
            let h2 = iter.next();
            if let (Some(h1), Some(h2)) = (h1, h2) {
                if let Ok(hex) =
                    u8::from_str_radix(std::str::from_utf8(&[h1, h2]).unwrap_or(""), 16)
                {
                    bytes.push(hex);
                    continue;
                }
                bytes.push(b'%');
                bytes.push(h1);
                bytes.push(h2);
            } else {
                bytes.push(b'%');
            }
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

fn uri_or_str_to_path(s: &str) -> Option<std::path::PathBuf> {
    let s = s.trim();
    let decoded = percent_decode(s);
    let path_str = if let Some(stripped) = decoded
        .strip_prefix("file://localhost")
        .or_else(|| decoded.strip_prefix("file://"))
    {
        if cfg!(windows) && stripped.starts_with('/') && stripped.chars().nth(2) == Some(':') {
            &stripped[1..]
        } else {
            stripped
        }
    } else {
        decoded.as_str()
    };
    let p = std::path::PathBuf::from(path_str);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

impl TrimApp {
    pub fn prompt_import_media(&mut self) {
        let config = FileDialogConfig::pick_file("Medya Dosyası Seç")
            .add_filter(
                "Tüm Desteklenen Medyalar",
                &[
                    "mp4", "MP4", "mov", "MOV", "mkv", "MKV", "webm", "WEBM", "m4v", "M4V", "avi",
                    "AVI", "ts", "TS", "mts", "MTS", "m2ts", "M2TS", "mp3", "MP3", "wav", "WAV",
                    "aac", "AAC", "flac", "FLAC", "ogg", "OGG", "m4a", "M4A", "png", "PNG", "jpg",
                    "JPG", "jpeg", "JPEG", "webp", "WEBP", "bmp", "BMP", "tiff", "TIFF", "gif",
                    "GIF",
                ],
            )
            .add_filter(
                "Video Dosyaları (*.mov, *.mp4, *.mkv...)",
                &[
                    "mov", "MOV", "mp4", "MP4", "mkv", "MKV", "webm", "WEBM", "m4v", "M4V", "avi",
                    "AVI", "ts", "TS", "mts", "MTS", "m2ts", "M2TS",
                ],
            )
            .add_filter(
                "Ses Dosyaları (*.mp3, *.wav, *.aac...)",
                &[
                    "mp3", "MP3", "wav", "WAV", "aac", "AAC", "flac", "FLAC", "ogg", "OGG", "m4a",
                    "M4A",
                ],
            )
            .add_filter(
                "Görseller (*.png, *.jpg, *.jpeg...)",
                &[
                    "png", "PNG", "jpg", "JPG", "jpeg", "JPEG", "webp", "WEBP", "bmp", "BMP",
                    "tiff", "TIFF",
                ],
            );
        if !self
            .dialogs
            .file_dialog_bridge
            .open(FileDialogRequest::ImportMedia, config)
        {
            self.set_status(
                "Dosya seçici penceresi zaten açık.",
                "File picker dialog is already open.",
            );
        }
    }

    pub fn prompt_custom_lut(&mut self, clip_id: String) {
        let config = FileDialogConfig::pick_file("3D LUT Dosyası Seç (.cube)")
            .add_filter("3D LUT (.cube)", &["cube"]);
        self.dialogs
            .file_dialog_bridge
            .open(FileDialogRequest::SelectCustomLut { clip_id }, config);
    }

    pub fn prompt_custom_font(&mut self, clip_id: String) {
        let config = FileDialogConfig::pick_file("Özel Font Dosyası Seç (.ttf, .otf)").add_filter(
            "Font Dosyaları (*.ttf, *.otf)",
            &["ttf", "otf", "TTF", "OTF"],
        );
        self.dialogs
            .file_dialog_bridge
            .open(FileDialogRequest::SelectCustomFont { clip_id }, config);
    }

    pub fn generate_and_insert_soundscape(
        &mut self,
        preset: trim_media::SoundscapePreset,
        duration_override: Option<f64>,
        char_count: usize,
        insert_time_override: Option<f64>,
    ) {
        let dur = duration_override
            .unwrap_or_else(|| preset.default_duration())
            .clamp(0.5, 30.0);
        match trim_media::synthesize_soundscape_wav(preset, dur, char_count) {
            Ok(wav_path) => {
                let p_str = wav_path.to_string_lossy().to_string();
                let media_id = if let Some(existing) = self
                    .project
                    .media_pool
                    .values()
                    .find(|m| m.file_path == p_str)
                {
                    existing.id.clone()
                } else {
                    let mut media_item = trim_core::media::MediaItem::new(&p_str);
                    media_item.media_type = MediaType::Audio;
                    media_item.duration = dur;
                    media_item.name = format!("{} ({:.1}s)", preset.label(), dur);
                    media_item.bin_id = self.media.media_bin_current_bin.clone();
                    let id = media_item.id.clone();
                    self.project.add_media(media_item);
                    self.playback.audio_mixer.preload_audio_async(&p_str);
                    id
                };

                let target_track_id = self
                    .project
                    .timeline
                    .get_track_by_id(&self.tools.target_audio_track)
                    .filter(|t| !t.locked)
                    .map(|t| t.id.clone())
                    .or_else(|| {
                        self.project
                            .timeline
                            .get_audio_tracks()
                            .into_iter()
                            .find(|t| !t.locked)
                            .map(|t| t.id.clone())
                    });

                let insert_t = insert_time_override.unwrap_or(self.playback.current_time);
                if let Some(track_id) = target_track_id {
                    let mut clip = Clip::new(&media_id, insert_t, insert_t + dur);
                    clip.name = preset.label().to_string();
                    clip.source_in = 0.0;
                    clip.source_out = Some(dur);
                    let cmd = Box::new(AddClipCommand::new(track_id, clip));
                    let _ = self.undo_stack.push(cmd, &mut self.project.timeline);
                    self.project.mark_dirty();
                    self.status_message = match self.lang() {
                        crate::i18n::Language::Turkish => format!(
                            "🎛 '{}' ({:.1}s) prosedürel olarak sentezlendi ve ses kanalına eklendi.",
                            preset.label(),
                            dur
                        ),
                        crate::i18n::Language::English => format!(
                            "🎛 Synthesized '{}' ({:.1}s) and added to audio track.",
                            preset.label(),
                            dur
                        ),
                    };
                } else {
                    self.status_message = match self.lang() {
                        crate::i18n::Language::Turkish => format!(
                            "🎛 '{}' ({:.1}s) sentezlendi ve medya havuzuna eklendi.",
                            preset.label(),
                            dur
                        ),
                        crate::i18n::Language::English => format!(
                            "🎛 Synthesized '{}' ({:.1}s) and added to media bin.",
                            preset.label(),
                            dur
                        ),
                    };
                }
            }
            Err(e) => {
                self.status_message = match self.lang() {
                    crate::i18n::Language::Turkish => {
                        format!("⚠ Prosedürel ses sentezlenemedi: {e}")
                    }
                    crate::i18n::Language::English => {
                        format!("⚠ Failed to synthesize procedural audio: {e}")
                    }
                };
            }
        }
    }

    pub fn generate_title_foley_for_clip(&mut self, track_id: &str, clip_id: &str) {
        let Some((dur, timeline_in, char_count)) = self
            .project
            .timeline
            .get_track_by_id(track_id)
            .and_then(|t| t.get_clip_by_id(clip_id))
            .map(|c| {
                let chars = c
                    .text_overlay
                    .as_ref()
                    .map(|txt| txt.content.chars().count().max(4))
                    .unwrap_or(18);
                (c.duration(), c.timeline_in, chars)
            })
        else {
            return;
        };
        self.generate_and_insert_soundscape(
            trim_media::SoundscapePreset::TypewriterFoley,
            Some(dur),
            char_count,
            Some(timeline_in),
        );
    }

    pub fn prompt_export_cube_lut(&mut self, track_id: &str, clip_id: &str) {
        let Some(clip) = self
            .project
            .timeline
            .get_track_by_id(track_id)
            .and_then(|t| t.get_clip_by_id(clip_id))
        else {
            return;
        };
        let cube_text = trim_core::color::bake_clip_grade_to_cube(clip, 33);
        let safe_name: String = clip
            .name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let default_file = if safe_name.trim_matches('_').is_empty() {
            "triM_grade.cube".to_string()
        } else {
            format!("{}_grade.cube", safe_name.trim_matches('_'))
        };
        let config =
            FileDialogConfig::save_file("3D LUT Olarak Kaydet (.cube)", Some(default_file))
                .add_filter("3D LUT (.cube)", &["cube"]);
        self.dialogs.file_dialog_bridge.open(
            FileDialogRequest::ExportCubeLut {
                cube_text,
                clip_name: clip.name.clone(),
            },
            config,
        );
    }

    pub fn update_media_bin_thumbnails(&mut self, ctx: &egui::Context) {
        // 1. Poll completed background thumbnails
        while let Some((m_id, thumb_path)) = self.media.thumbnail_gen.poll_thumbnail() {
            if let std::collections::hash_map::Entry::Vacant(e) =
                self.media.media_bin_textures.entry(m_id.clone())
            {
                if let Ok(dyn_img) = image::open(&thumb_path) {
                    let rgba = dyn_img.to_rgba8();
                    let color_img = ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    );
                    let tex = ctx.load_texture(
                        format!("thumb_{}", m_id),
                        color_img,
                        TextureOptions::LINEAR,
                    );
                    e.insert(tex);
                    ctx.request_repaint();
                }
            }
        }

        // 2. Queue missing thumbnails & 8-tile filmstrips to background worker (zero UI blocking)
        for (m_id, item) in &self.project.media_pool {
            if !self.media.media_bin_textures.contains_key(m_id) {
                self.media.thumbnail_gen.request_thumbnail(item);
            }
            if item.media_type == MediaType::Video {
                let strip_key = format!("strip:{}", m_id);
                if !self.media.media_bin_textures.contains_key(&strip_key) {
                    self.media.thumbnail_gen.request_filmstrip(item);
                }
            }
        }
    }

    pub fn smart_scene_cut_selected_clip(&mut self) {
        let selected = self.canvas_state.selected_clip_pairs.first().cloned();
        let Some((tr_id, cl_id)) = selected else {
            self.set_status(
                "Lütfen önce sahne tespiti yapılacak bir video klibi seçin",
                "Please select a video clip first for scene detection",
            );
            return;
        };

        let clip_info = if let Some(tr) = self.project.timeline.get_track_by_id(&tr_id) {
            tr.get_clip_by_id(&cl_id).cloned()
        } else {
            None
        };

        let Some(clip) = clip_info else {
            self.set_status("Seçili klip bulunamadı", "Selected clip not found");
            return;
        };

        let media_path = if let Some(media) = self.project.get_media(&clip.media_id) {
            std::path::PathBuf::from(&media.file_path)
        } else {
            std::path::PathBuf::from(&clip.media_id)
        };

        if !media_path.exists() {
            self.status_message = "Klibin kaynak video dosyası bulunamadı".to_string();
            return;
        }

        let source_in = clip.source_in;
        let source_out = clip.effective_source_out();

        self.status_message = "Sahneler arka planda taranıyor...".to_string();
        self.bg_tasks.active_count += 1;
        self.bg_tasks
            .cancel_flag
            .store(false, std::sync::atomic::Ordering::Release);
        let tx = self.bg_tasks.tx.clone();
        std::thread::spawn(move || {
            let result = trim_media::detect_scene_changes(&media_path, source_in, source_out, 0.40);
            let _ = tx.send(crate::app::BackgroundTaskMsg::SceneDetectDone {
                track_id: tr_id,
                clip_id: cl_id,
                result,
            });
        });
    }

    pub fn open_silence_cut_dialog_for_selected(&mut self) {
        let selected = self.canvas_state.selected_clip_pairs.first().cloned();
        let Some((tr_id, cl_id)) = selected else {
            self.set_status(
                "Lütfen önce sessizlikleri kesilecek bir klip seçin",
                "Please select a clip first to cut silences",
            );
            return;
        };

        let clip_info = if let Some(tr) = self.project.timeline.get_track_by_id(&tr_id) {
            tr.get_clip_by_id(&cl_id).cloned()
        } else {
            None
        };

        let Some(clip) = clip_info else {
            self.set_status("Seçili klip bulunamadı", "Selected clip not found");
            return;
        };

        let name = if !clip.name.is_empty() {
            clip.name.clone()
        } else if let Some(media) = self.project.get_media(&clip.media_id) {
            media.name.clone()
        } else {
            "Klip".to_string()
        };

        self.dialogs
            .silence_dialog
            .open(tr_id, cl_id, name, clip.duration());
    }

    pub fn detect_silence_for_dialog(
        &mut self,
        track_id: &str,
        clip_id: &str,
        noise_db: f32,
        min_dur: f64,
    ) {
        let clip_info = if let Some(tr) = self.project.timeline.get_track_by_id(track_id) {
            tr.get_clip_by_id(clip_id).cloned()
        } else {
            None
        };
        let Some(clip) = clip_info else {
            self.dialogs.silence_dialog.status_text = "Klip bulunamadı".to_string();
            self.dialogs.silence_dialog.is_analyzing = false;
            return;
        };

        let media_path = if let Some(media) = self.project.get_media(&clip.media_id) {
            std::path::PathBuf::from(&media.file_path)
        } else {
            std::path::PathBuf::from(&clip.media_id)
        };

        if !media_path.exists() {
            self.dialogs.silence_dialog.status_text = "Kaynak medya dosyası bulunamadı".to_string();
            self.dialogs.silence_dialog.is_analyzing = false;
            return;
        }

        let source_in = clip.source_in;
        let source_out = clip.effective_source_out();
        let padding = self.dialogs.silence_dialog.padding;
        self.bg_tasks.active_count += 1;
        self.bg_tasks
            .cancel_flag
            .store(false, std::sync::atomic::Ordering::Release);
        let tx = self.bg_tasks.tx.clone();
        std::thread::spawn(move || {
            let result = trim_media::detect_silence_regions(
                &media_path,
                source_in,
                source_out,
                noise_db,
                min_dur,
            );
            let _ = tx.send(crate::app::BackgroundTaskMsg::SilenceDetectDone {
                source_in,
                source_out,
                padding,
                result,
            });
        });
    }

    pub fn open_transcribe_dialog_for_selected(&mut self) {
        let selected = self.canvas_state.selected_clip_pairs.first().cloned();
        let Some((tr_id, cl_id)) = selected else {
            self.set_status(
                "Lütfen önce deşifre edilecek bir klip seçin",
                "Please select a clip first to transcribe",
            );
            return;
        };

        let clip_info = if let Some(tr) = self.project.timeline.get_track_by_id(&tr_id) {
            tr.get_clip_by_id(&cl_id).cloned()
        } else {
            None
        };
        let Some(clip) = clip_info else {
            self.set_status("Klip bulunamadı", "Clip not found");
            return;
        };

        let media_path = if let Some(media) = self.project.get_media(&clip.media_id) {
            media.file_path.clone()
        } else {
            clip.media_id.clone()
        };

        let name = if !clip.name.is_empty() {
            clip.name.clone()
        } else {
            "Klip".to_string()
        };

        self.dialogs.transcribe_dialog.open(media_path, name);
    }

    pub fn open_screen_record_dialog(&mut self) {
        self.dialogs.screen_record_dialog.open();
    }

    pub fn insert_source_to_timeline(&mut self, is_overwrite: bool) {
        let Some(ref m_id) = self.monitor.source_state.media_id.clone() else {
            self.set_status(
                "Kaynak monitöründe seçili klip yok",
                "No clip selected in Source Monitor",
            );
            return;
        };
        let (media_duration, media_type, media_name, media_fps, media_w, media_h) =
            match self.project.get_media(m_id) {
                Some(m) => (
                    m.duration,
                    m.media_type,
                    m.name.clone(),
                    m.fps,
                    m.width,
                    m.height,
                ),
                None => return,
            };

        let start_in = self
            .monitor
            .source_state
            .mark_in
            .unwrap_or(0.0)
            .clamp(0.0, media_duration);
        let end_out = self
            .monitor
            .source_state
            .mark_out
            .unwrap_or(media_duration)
            .clamp(start_in, media_duration);
        let clip_dur = if media_type == MediaType::Image {
            5.0
        } else {
            (end_out - start_in).max(0.1)
        };

        let target_track_id = if media_type == MediaType::Audio {
            self.project
                .timeline
                .get_track_by_id(&self.tools.target_audio_track)
                .map(|t| t.id.clone())
                .or_else(|| {
                    self.project
                        .timeline
                        .get_audio_tracks()
                        .first()
                        .map(|t| t.id.clone())
                })
        } else {
            self.project
                .timeline
                .get_track_by_id(&self.tools.target_video_track)
                .map(|t| t.id.clone())
                .or_else(|| {
                    self.project
                        .timeline
                        .get_video_tracks()
                        .first()
                        .map(|t| t.id.clone())
                })
        };

        let Some(target_track_id) = target_track_id else {
            log::warn!("Hedef kanal bulunamadı (medya tipi: {:?})", media_type);
            self.status_message = "Hedef kanal bulunamadı".to_string();
            return;
        };

        if let Some(track) = self.project.timeline.get_track_by_id(&target_track_id) {
            if track.locked {
                self.status_message = "Hedef kanal kilitli, ekleme yapılamaz".to_string();
                return;
            }
        }

        let insert_time = self.playback.current_time;

        let mut commands: Vec<Box<dyn Command>> = Vec::new();

        // Ripple insert: shift downstream clips forward on target track
        if !is_overwrite {
            let mut moves = Vec::new();
            if let Some(track) = self.project.timeline.get_track_by_id(&target_track_id) {
                for c in &track.clips {
                    if c.timeline_in >= insert_time {
                        moves.push((
                            target_track_id.clone(),
                            c.id.clone(),
                            c.timeline_in,
                            c.timeline_in + clip_dur,
                        ));
                    }
                }
            }
            if !moves.is_empty() {
                commands.push(Box::new(MoveMultipleClipsCommand::new(moves)));
            }
        }

        let has_audio = media_type == MediaType::Audio
            || self
                .project
                .get_media(m_id)
                .map(|m| m.has_audio())
                .unwrap_or(false);
        let is_video_track = self
            .project
            .timeline
            .get_track_by_id(&target_track_id)
            .map(|t| t.track_type == trim_core::track::TrackType::Video)
            .unwrap_or(false);

        let link_group = if has_audio && is_video_track {
            Some(uuid::Uuid::new_v4().to_string())
        } else {
            None
        };

        let mut new_clip = Clip::new(m_id.clone(), insert_time, insert_time + clip_dur);
        new_clip.name = media_name.clone();
        new_clip.source_in = start_in;
        new_clip.source_out = Some(end_out);
        new_clip.linked_group_id = link_group.clone();

        if self
            .project
            .timeline
            .tracks
            .iter()
            .all(|t| t.clips.is_empty())
        {
            if media_fps > 1.0 {
                self.project.set_fps(media_fps);
            }
            if media_w > 0 && media_h > 0 {
                self.project.set_resolution(media_w, media_h);
            }
        }

        commands.push(Box::new(AddClipCommand::new(
            target_track_id.clone(),
            new_clip,
        )));

        if let Some(gid) = link_group {
            let audio_track_id = self
                .project
                .timeline
                .find_or_create_corresponding_audio_track(&target_track_id);

            if !is_overwrite {
                let mut audio_moves = Vec::new();
                if let Some(track) = self.project.timeline.get_track_by_id(&audio_track_id) {
                    for c in &track.clips {
                        if c.timeline_in >= insert_time {
                            audio_moves.push((
                                audio_track_id.clone(),
                                c.id.clone(),
                                c.timeline_in,
                                c.timeline_in + clip_dur,
                            ));
                        }
                    }
                }
                if !audio_moves.is_empty() {
                    commands.push(Box::new(MoveMultipleClipsCommand::new(audio_moves)));
                }
            }

            let mut audio_clip = Clip::new(m_id.clone(), insert_time, insert_time + clip_dur);
            audio_clip.name = format!("{} (Ses)", media_name);
            audio_clip.source_in = start_in;
            audio_clip.source_out = Some(end_out);
            audio_clip.linked_group_id = Some(gid);

            commands.push(Box::new(AddClipCommand::new(audio_track_id, audio_clip)));
        }

        let cmd: Box<dyn Command> = if commands.len() == 1 {
            commands.remove(0)
        } else {
            let action_name = if is_overwrite {
                "Klip Üzerine Yaz (Overwrite)"
            } else {
                "Klip Araya Ekle (Insert)"
            };
            Box::new(MacroCommand::new(action_name, commands))
        };
        let _ = self.undo_stack.push(cmd, &mut self.project.timeline);

        self.project.mark_dirty();

        self.seek(insert_time + clip_dur);
        if is_overwrite {
            self.set_status("Klip üzerine yazıldı (Overwrite)", "Clip overwritten");
        } else {
            self.set_status("Klip eklendi (Insert)", "Clip inserted");
        }
    }
}
