use super::{BackgroundTaskMsg, TrimApp};
use crate::i18n::Language;
use std::time::Instant;
use trim_commands::commands::*;
use trim_export::queue::RenderQueueEvent;
use trim_export::runner::ExportMessage;

impl TrimApp {
    pub(crate) fn poll_background_work(&mut self, ctx: &egui::Context) {
        // Window drag & drop files from OS file manager
        let dropped_paths: Vec<std::path::PathBuf> = ctx.input(|i| {
            let mut paths = Vec::new();
            for file in &i.raw.dropped_files {
                paths.extend(crate::app::media_actions::parse_dropped_paths(file));
            }
            paths
        });
        for path in dropped_paths {
            self.import_media_path(&path);
        }

        // Autosave check
        let autosave_secs = self.preferences.autosave_interval_secs;
        if autosave_secs > 0
            && self.persistence.last_autosave.elapsed().as_secs() >= autosave_secs
            && self.project.is_dirty
        {
            let _ = self.persistence.autosave_mgr.save_snapshot(&self.project);
            self.persistence.last_autosave = Instant::now();
        }

        // Poll background OS file dialogs non-blockingly and reap finished helper processes
        self.poll_file_dialogs(ctx);
        self.bg_tasks.helper_processes.poll_reap();

        // Check background export messages
        let mut export_finished = false;
        if let Some(rx) = &self.export.export_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    ExportMessage::Progress(pct) => {
                        self.dialogs.export_dialog.progress = pct;
                        self.dialogs.export_dialog.status_text = format!("{:.1}%", pct);
                    }
                    ExportMessage::Status(s) => {
                        self.dialogs.export_dialog.status_text = s;
                    }
                    ExportMessage::Finished(res) => {
                        self.dialogs.export_dialog.is_exporting = false;
                        self.dialogs.export_dialog.is_open = false;
                        export_finished = true;
                        match res {
                            Ok(p) => {
                                self.status_message = match self.lang() {
                                    Language::Turkish => format!("Dışa aktarma tamamlandı: {}", p),
                                    Language::English => format!("Export complete: {}", p),
                                }
                            }
                            Err(e) => {
                                self.status_message = match self.lang() {
                                    Language::Turkish => format!(
                                        "Dışa aktarma hatası: {} (FFmpeg kurulumunu, medya dosyalarını ve hedef disk alanı/izinlerini kontrol edin)",
                                        e
                                    ),
                                    Language::English => format!(
                                        "Export failed: {} (check FFmpeg installation, source media, and target disk space/permissions)",
                                        e
                                    ),
                                };
                            }
                        }
                    }
                }
            }
        }
        if export_finished {
            self.export.export_rx = None;
        }

        // Poll sequential background render queue
        let queue_events = self.export.render_queue.poll();
        let mut queue_dirty = false;
        for ev in queue_events {
            match ev {
                RenderQueueEvent::JobProgress { .. } => {
                    ctx.request_repaint();
                }
                RenderQueueEvent::JobCompleted { output_path, .. } => {
                    queue_dirty = true;
                    self.status_message = match self.lang() {
                        Language::Turkish => format!("Kuyruk işi tamamlandı: {}", output_path),
                        Language::English => format!("Queue job completed: {}", output_path),
                    };
                    ctx.request_repaint();
                }
                RenderQueueEvent::JobFailed { error, .. } => {
                    queue_dirty = true;
                    self.status_message = match self.lang() {
                        Language::Turkish => format!("Kuyruk işinde hata: {}", error),
                        Language::English => format!("Queue job failed: {}", error),
                    };
                    ctx.request_repaint();
                }
                RenderQueueEvent::QueueFinished => {
                    queue_dirty = true;
                    self.set_status(
                        "Tüm render kuyruğu tamamlandı!",
                        "All render queue jobs completed!",
                    );
                    ctx.request_repaint();
                }
            }
        }
        if queue_dirty {
            if let Err(e) = self
                .export
                .render_queue
                .save_to_path(&trim_export::queue::RenderQueue::default_state_path())
            {
                log::warn!("Render queue save failed: {}", e);
            }
        }

        // Check background proxy generation messages
        if let Some(rx) = &self.bg_tasks.proxy_rx {
            while let Ok((m_id, res)) = rx.try_recv() {
                self.bg_tasks.proxy_generating_ids.retain(|id| id != &m_id);
                match res {
                    Ok(p_path) => {
                        if let Some(m) = self.project.get_media_mut(&m_id) {
                            m.proxy_path = Some(p_path);
                        }
                        self.status_message = crate::i18n::pick(
                            Language::from_code(&self.preferences.language),
                            "⚡ 720p Proxy başarıyla oluşturuldu!",
                            "⚡ 720p Proxy generated successfully!",
                        )
                        .to_string();
                    }
                    Err(e) => {
                        self.status_message = match self.lang() {
                            Language::Turkish => format!("Proxy hatası: {}", e),
                            Language::English => format!("Proxy error: {}", e),
                        };
                    }
                }
            }
        }

        // Poll asynchronous background tasks (scene cut, silence detect, Whisper transcription)
        let bg_msgs: Vec<BackgroundTaskMsg> = self.bg_tasks.rx.try_iter().collect();
        for msg in bg_msgs {
            ctx.request_repaint();
            let is_cancellable_task = matches!(
                msg,
                BackgroundTaskMsg::SceneDetectDone { .. }
                    | BackgroundTaskMsg::SilenceDetectDone { .. }
                    | BackgroundTaskMsg::TranscribeDone { .. }
                    | BackgroundTaskMsg::BundleDone { .. }
                    | BackgroundTaskMsg::MotionTrackDone { .. }
                    | BackgroundTaskMsg::BeatDetectDone { .. }
                    | BackgroundTaskMsg::AutoReframeDone { .. }
                    | BackgroundTaskMsg::WhisperModelDownloadDone { .. }
            );
            if is_cancellable_task {
                self.bg_tasks.active_count = self.bg_tasks.active_count.saturating_sub(1);
                let cancelled = self
                    .bg_tasks
                    .cancel_flag
                    .load(std::sync::atomic::Ordering::Acquire);
                if self.bg_tasks.active_count == 0 {
                    self.bg_tasks
                        .cancel_flag
                        .store(false, std::sync::atomic::Ordering::Release);
                }
                if cancelled {
                    match msg {
                        BackgroundTaskMsg::SilenceDetectDone { .. } => {
                            self.dialogs.silence_dialog.is_analyzing = false;
                        }
                        BackgroundTaskMsg::TranscribeDone { .. } => {
                            self.dialogs.transcribe_dialog.is_transcribing = false;
                        }
                        BackgroundTaskMsg::WhisperModelDownloadDone { .. } => {
                            self.dialogs.transcribe_dialog.is_downloading_model = false;
                        }
                        _ => {}
                    }
                    self.status_message = match self.lang() {
                        Language::Turkish => "Arka plan işlemi iptal edildi.".to_string(),
                        Language::English => "Background task cancelled.".to_string(),
                    };
                    continue;
                }
            }
            match msg {
                BackgroundTaskMsg::WhisperModelDownloadDone { model_name, result } => {
                    self.dialogs.transcribe_dialog.is_downloading_model = false;
                    match result {
                        Ok(path) => {
                            self.dialogs.transcribe_dialog.status_message = match self.lang() {
                                Language::Turkish => format!(
                                    "✓ '{model_name}' modeli indirildi ({})",
                                    path.display()
                                ),
                                Language::English => format!(
                                    "✓ Model '{model_name}' downloaded ({})",
                                    path.display()
                                ),
                            };
                        }
                        Err(err) => {
                            self.dialogs.transcribe_dialog.status_message = err;
                        }
                    }
                }
                BackgroundTaskMsg::AutoReframeDone {
                    track_id,
                    clip_id,
                    result,
                } => match result {
                    Ok(kfs) => {
                        if kfs.is_empty() {
                            self.set_status(
                                "📱 Otomatik kadrajlama için anahtar kare üretilemedi.",
                                "📱 No keyframes produced for auto-reframe.",
                            );
                        } else if let Some(before) = self
                            .project
                            .timeline
                            .get_track_by_id(&track_id)
                            .and_then(|t| t.get_clip_by_id(&clip_id))
                            .cloned()
                        {
                            let mut after = before.clone();
                            let proj_w = (self.project.timeline.width.max(1)) as f64;
                            let proj_h = (self.project.timeline.height.max(1)) as f64;
                            let (src_w, src_h) = self
                                .project
                                .get_media(&before.media_id)
                                .map(|m| (m.width.max(1) as f64, m.height.max(1) as f64))
                                .unwrap_or((1920.0, 1080.0));
                            let src_aspect = src_w / src_h;
                            let target_aspect = 9.0 / 16.0;
                            let portrait_seq = proj_h > proj_w;

                            let mut pos_x_kfs = Vec::with_capacity(kfs.len());
                            if portrait_seq {
                                let seq_aspect = proj_w / proj_h;
                                let fill_scale = (src_aspect / seq_aspect).max(1.0);
                                let final_w = proj_w * fill_scale;
                                let max_pan = ((final_w - proj_w) * 0.5).max(0.0);
                                after.scale = fill_scale;
                                after.crop_left = 0.0;
                                after.crop_right = 0.0;
                                for kf in &kfs {
                                    let cx = kf.normalized_center_x.clamp(0.0, 1.0) as f64;
                                    let px = ((0.5 - cx) * final_w).clamp(-max_pan, max_pan);
                                    pos_x_kfs.push(trim_core::keyframe::Keyframe::new(
                                        kf.time_offset,
                                        px,
                                        trim_core::keyframe::Interpolation::EaseInOut,
                                    ));
                                }
                            } else {
                                let window_frac = (target_aspect / src_aspect).clamp(0.1, 1.0);
                                let mean_cx = kfs
                                    .iter()
                                    .map(|k| k.normalized_center_x.clamp(0.0, 1.0) as f64)
                                    .sum::<f64>()
                                    / kfs.len() as f64;
                                let half_win = window_frac * 0.5;
                                let center = mean_cx.clamp(half_win, 1.0 - half_win);
                                after.crop_left = (center - half_win).clamp(0.0, 0.95) as f32;
                                after.crop_right =
                                    (1.0 - (center + half_win)).clamp(0.0, 0.95) as f32;
                                let max_pan = (proj_w * 0.5 * (1.0 - window_frac)).max(0.0);
                                for kf in &kfs {
                                    let cx = kf.normalized_center_x.clamp(0.0, 1.0) as f64;
                                    let px = ((0.5 - cx) * proj_w).clamp(-max_pan, max_pan);
                                    pos_x_kfs.push(trim_core::keyframe::Keyframe::new(
                                        kf.time_offset,
                                        px,
                                        trim_core::keyframe::Interpolation::EaseInOut,
                                    ));
                                }
                            }

                            if let Some(first) = pos_x_kfs.first() {
                                after.pos_x = first.value;
                            }
                            let kf_count = pos_x_kfs.len();
                            after.keyframes.insert("pos_x".to_string(), pos_x_kfs);

                            let cmd = Box::new(trim_commands::ModifyClipCommand::new(
                                "Otomatik Kadrajla (9:16)",
                                track_id,
                                before,
                                after,
                            ));
                            if let Err(err) = self.undo_stack.push(cmd, &mut self.project.timeline)
                            {
                                self.status_message = match self.lang() {
                                    Language::Turkish => {
                                        format!("Otomatik kadrajlama uygulanamadı: {err}")
                                    }
                                    Language::English => {
                                        format!("Failed to apply auto-reframe: {err}")
                                    }
                                };
                            } else {
                                self.media.video_engine.clear_cache();
                                self.monitor.last_rendered_monitor_frame = None;
                                self.monitor.scopes_panel.mark_dirty();
                                self.project.mark_dirty();
                                self.status_message = match self.lang() {
                                    Language::Turkish => {
                                        if portrait_seq {
                                            format!(
                                                "📱 Otomatik kadrajlama (9:16) uygulandı ({kf_count} keyframe)."
                                            )
                                        } else {
                                            format!(
                                                "📱 9:16 dikey kırpma ve takip uygulandı ({kf_count} keyframe). Tam ekran için sekansı 9:16 yapabilirsiniz."
                                            )
                                        }
                                    }
                                    Language::English => {
                                        if portrait_seq {
                                            format!(
                                                "📱 Auto-reframe (9:16) applied ({kf_count} keyframes)."
                                            )
                                        } else {
                                            format!(
                                                "📱 9:16 crop & tracking applied ({kf_count} keyframes). Switch sequence to 9:16 to fill vertically."
                                            )
                                        }
                                    }
                                };
                            }
                        }
                    }
                    Err(e) => {
                        self.status_message = match self.lang() {
                            Language::Turkish => format!("Otomatik kadrajlama hatası: {e}"),
                            Language::English => format!("Auto-reframe error: {e}"),
                        };
                    }
                },
                BackgroundTaskMsg::BeatDetectDone {
                    track_id,
                    clip_id,
                    result,
                } => match result {
                    Ok(beat_res) => {
                        if beat_res.beat_times.is_empty() {
                            self.set_status(
                                "♪ Klipte belirgin ritim vuruşu algılanmadı.",
                                "♪ No significant rhythmic beats detected in clip.",
                            );
                        } else if let Some(clip) = self
                            .project
                            .timeline
                            .get_track_by_id(&track_id)
                            .and_then(|t| t.get_clip_by_id(&clip_id))
                            .cloned()
                        {
                            let mut cmds: Vec<Box<dyn trim_commands::Command>> = Vec::new();
                            let existing = &self.project.timeline.markers;
                            for &src_t in &beat_res.beat_times {
                                let tl_t = clip.timeline_in + (src_t - clip.source_in) / clip.speed;
                                if tl_t < clip.timeline_in + 0.02 || tl_t > clip.timeline_out - 0.02
                                {
                                    continue;
                                }
                                if existing.iter().any(|m| (m.time - tl_t).abs() < 0.08) {
                                    continue;
                                }
                                let idx = cmds.len() + 1;
                                let label = format!("Beat {idx}");
                                let marker =
                                    trim_core::marker::Marker::with_details(tl_t, label, "#38BDF8");
                                cmds.push(Box::new(trim_commands::AddMarkerCommand::new(marker)));
                            }
                            let added = cmds.len();
                            if added == 0 {
                                self.set_status(
                                    "♪ Klip sınırları içinde yeni beat marker bulunamadı.",
                                    "♪ No new beat markers found within clip bounds.",
                                );
                            } else {
                                let macro_cmd = Box::new(trim_commands::MacroCommand::new(
                                    "Ritim İşaretçileri Ekle (Beat)",
                                    cmds,
                                ));
                                if self
                                    .undo_stack
                                    .push(macro_cmd, &mut self.project.timeline)
                                    .is_ok()
                                {
                                    self.project.mark_dirty();
                                    let bpm_str = beat_res
                                        .estimated_bpm
                                        .map(|b| format!(" (~{b:.0} BPM)"))
                                        .unwrap_or_default();
                                    self.status_message = match self.lang() {
                                        Language::Turkish => format!(
                                            "♪ {added} ritim işaretçisi (Beat Marker) eklendi{bpm_str}."
                                        ),
                                        Language::English => {
                                            format!("♪ Added {added} beat marker(s){bpm_str}.")
                                        }
                                    };
                                }
                            }
                        }
                    }
                    Err(err) => {
                        self.status_message = match self.lang() {
                            Language::Turkish => format!("⚠ Ritim analizi başarısız: {err}"),
                            Language::English => format!("⚠ Beat detection failed: {err}"),
                        };
                    }
                },
                BackgroundTaskMsg::SceneDetectDone {
                    track_id,
                    clip_id,
                    result,
                } => match result {
                    Ok(source_cuts) => {
                        if source_cuts.is_empty() {
                            self.set_status(
                                "Klipte belirgin sahne geçişi algılanmadı (Eşik: 0.40)",
                                "No significant scene cuts detected in clip (Threshold: 0.40)",
                            );
                        } else if let Some(clip) = self
                            .project
                            .timeline
                            .get_track_by_id(&track_id)
                            .and_then(|t| t.get_clip_by_id(&clip_id))
                            .cloned()
                        {
                            let timeline_cuts: Vec<f64> = source_cuts
                                .iter()
                                .map(|&s| clip.timeline_in + (s - clip.source_in) / clip.speed)
                                .filter(|&t| {
                                    t > clip.timeline_in + 0.05 && t < clip.timeline_out - 0.05
                                })
                                .collect();
                            let count = timeline_cuts.len();
                            if count == 0 {
                                self.set_status(
                                    "Klip sınırları içinde yeni sahne kesimi bulunamadı",
                                    "No new scene cuts found within clip bounds",
                                );
                            } else {
                                let cmd = Box::new(trim_commands::BatchSplitClipCommand::new(
                                    &track_id,
                                    &clip_id,
                                    timeline_cuts,
                                ));
                                if let Err(e) =
                                    self.undo_stack.push(cmd, &mut self.project.timeline)
                                {
                                    self.status_message = match self.lang() {
                                        Language::Turkish => {
                                            format!("⚠ Sahne kesimi başarısız: {e}")
                                        }
                                        Language::English => format!("⚠ Scene cut failed: {e}"),
                                    };
                                } else {
                                    self.project.mark_dirty();
                                    self.status_message = match self.lang() {
                                        Language::Turkish => format!(
                                            "Akıllı Kesim Tamamlandı: {} yeni sahne algılandı ve bölündü",
                                            count
                                        ),
                                        Language::English => format!(
                                            "Smart Cut Complete: {} new scene(s) detected and split",
                                            count
                                        ),
                                    };
                                }
                            }
                        }
                    }
                    Err(e) => {
                        self.status_message = match self.lang() {
                            Language::Turkish => format!(
                                "Sahne algılama başarısız: {} (FFmpeg ve medya dosyasının okunabilirliğini kontrol edin)",
                                e
                            ),
                            Language::English => format!(
                                "Scene detection failed: {} (check FFmpeg and media file readability)",
                                e
                            ),
                        };
                    }
                },
                BackgroundTaskMsg::SilenceDetectDone {
                    source_in,
                    source_out,
                    padding,
                    result,
                } => match result {
                    Ok(silences) => {
                        let speech = trim_media::calculate_speech_intervals(
                            source_in, source_out, &silences, padding,
                        );
                        self.dialogs
                            .silence_dialog
                            .set_analysis_results(silences, speech);
                    }
                    Err(e) => {
                        self.dialogs.silence_dialog.status_text = format!("Hata: {}", e);
                        self.dialogs.silence_dialog.is_analyzing = false;
                    }
                },
                BackgroundTaskMsg::TranscribeDone { result } => match result {
                    Ok(entries) => {
                        let count = entries.len();
                        let subtitle_clips =
                            trim_core::subtitles::subtitle_entries_to_clips(&entries, 42.0);
                        let target_tr = self
                            .project
                            .timeline
                            .get_video_tracks()
                            .first()
                            .map(|t| t.id.clone())
                            .unwrap_or_else(|| self.project.timeline.add_new_video_track());
                        let cmds: Vec<Box<dyn trim_commands::Command>> = subtitle_clips
                            .into_iter()
                            .map(|c| {
                                Box::new(AddClipCommand::new(&target_tr, c))
                                    as Box<dyn trim_commands::Command>
                            })
                            .collect();
                        if !cmds.is_empty() {
                            let macro_cmd = Box::new(trim_commands::MacroCommand::new(
                                "Otomatik Deşifre Altyazıları",
                                cmds,
                            ));
                            if let Err(e) =
                                self.undo_stack.push(macro_cmd, &mut self.project.timeline)
                            {
                                self.status_message = match self.lang() {
                                    Language::Turkish => format!("⚠ Altyazı eklenemedi: {e}"),
                                    Language::English => format!("⚠ Failed to add subtitles: {e}"),
                                };
                            } else {
                                self.project.mark_dirty();
                                self.status_message = match self.lang() {
                                    Language::Turkish => format!(
                                        "{} adet altyazı başarıyla oluşturuldu ve eklendi",
                                        count
                                    ),
                                    Language::English => {
                                        format!("Generated and added {} subtitle(s)", count)
                                    }
                                };
                            }
                        } else {
                            self.status_message = match self.lang() {
                                Language::Turkish => format!(
                                    "{} adet altyazı başarıyla oluşturuldu ve eklendi",
                                    count
                                ),
                                Language::English => {
                                    format!("Generated and added {} subtitle(s)", count)
                                }
                            };
                        }
                        self.dialogs.transcribe_dialog.close();
                    }
                    Err(e) => {
                        self.dialogs.transcribe_dialog.is_transcribing = false;
                        self.dialogs.transcribe_dialog.status_message = e;
                    }
                },
                BackgroundTaskMsg::BundleDone { target_dir, result } => match result {
                    Ok((count, bytes)) => {
                        let mb = bytes as f64 / (1024.0 * 1024.0);
                        self.status_message = match self.lang() {
                            Language::Turkish => format!(
                                "Proje başarıyla paketlendi: {} dosya ({:.1} MB) -> {:?}",
                                count, mb, target_dir
                            ),
                            Language::English => format!(
                                "Project bundled successfully: {} file(s) ({:.1} MB) -> {:?}",
                                count, mb, target_dir
                            ),
                        };
                    }
                    Err(e) => {
                        self.status_message = match self.lang() {
                            Language::Turkish => format!(
                                "Paketleme hatası: {} (hedef klasör izinlerini ve boş disk alanını kontrol edin)",
                                e
                            ),
                            Language::English => format!(
                                "Bundle failed: {} (check target folder permissions and available disk space)",
                                e
                            ),
                        };
                    }
                },
                BackgroundTaskMsg::MotionTrackDone {
                    track_id,
                    clip_id,
                    mask_index,
                    old_masks,
                    result,
                } => match result {
                    Ok(samples) => {
                        let mut new_masks = old_masks.clone();
                        if let Some(target_mask) = new_masks.get_mut(mask_index) {
                            let mut kf_x = Vec::with_capacity(samples.len());
                            let mut kf_y = Vec::with_capacity(samples.len());
                            for (t, cx, cy) in &samples {
                                kf_x.push(trim_core::keyframe::Keyframe::new(
                                    *t,
                                    (cx + 0.5).clamp(0.02, 0.98),
                                    trim_core::keyframe::Interpolation::EaseInOut,
                                ));
                                kf_y.push(trim_core::keyframe::Keyframe::new(
                                    *t,
                                    (cy + 0.5).clamp(0.02, 0.98),
                                    trim_core::keyframe::Interpolation::EaseInOut,
                                ));
                            }
                            target_mask.keyframes.insert("pos_x".to_string(), kf_x);
                            target_mask.keyframes.insert("pos_y".to_string(), kf_y);
                        }
                        let cmd = Box::new(trim_commands::SetClipMasksCommand::new(
                            track_id, clip_id, old_masks, new_masks,
                        ));
                        if self
                            .undo_stack
                            .push(cmd, &mut self.project.timeline)
                            .is_ok()
                        {
                            self.project.mark_dirty();
                            self.monitor.last_rendered_monitor_frame = None;
                            self.media.video_engine.last_rendered_frame = None;
                            self.status_message = match self.lang() {
                                Language::Turkish => format!(
                                    "🎯 Maske hareket takibi tamamlandı ({} anahtar kare oluşturuldu)",
                                    samples.len()
                                ),
                                Language::English => format!(
                                    "🎯 Mask motion tracking complete ({} keyframe(s) created)",
                                    samples.len()
                                ),
                            };
                        }
                    }
                    Err(err) => {
                        self.status_message = match self.lang() {
                            Language::Turkish => format!("⚠ Hareket takibi başarısız: {}", err),
                            Language::English => format!("⚠ Motion tracking failed: {}", err),
                        };
                    }
                },
                BackgroundTaskMsg::MediaAnalyzed { bin_id, result } => match result {
                    Ok(item) => self.finish_import_media_item(item, bin_id),
                    Err(e) => {
                        self.status_message = match self.lang() {
                            Language::Turkish => format!("Medya analizi başarısız: {}", e),
                            Language::English => format!("Media analysis failed: {}", e),
                        };
                    }
                },
                BackgroundTaskMsg::ProjectAudioProbed {
                    media_id,
                    codec,
                    channels,
                    sample_rate,
                    file_path,
                } => {
                    if let Some(item) = self.project.media_pool.get_mut(&media_id) {
                        item.audio_codec = codec;
                        item.audio_channels = channels;
                        item.audio_sample_rate = sample_rate;
                    }
                    self.playback.audio_mixer.preload_audio_async(&file_path);
                }
            }
        }

        if self.media.active_voiceover.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}
