//! Playback controls, frame stepping, shuttle speeds, and clock synchronization.

use crate::app::TrimApp;
use egui::{Color32, ColorImage, Pos2, Rect, RichText, TextureOptions, Vec2};
use std::time::Instant;
use trim_core::media::MediaType;

impl TrimApp {
    pub fn toggle_play(&mut self) {
        if self.playback.is_playing {
            self.pause();
        } else {
            self.playback.playback_speed = 1.0;
            self.play();
        }
    }

    pub fn play(&mut self) {
        if self.monitor.source_state.is_playing {
            self.monitor.source_state.is_playing = false;
            self.monitor.source_state.clock_start = None;
        }
        let dur = self.project.timeline.duration();
        if dur > 0.0 {
            if self.playback.playback_speed >= 0.0 && self.playback.current_time >= dur {
                self.playback.current_time = 0.0;
            } else if self.playback.playback_speed < 0.0 && self.playback.current_time <= 0.0 {
                self.playback.current_time = dur;
            }
        }
        self.playback.is_playing = true;
        self.playback.audio_worker.start(
            self.project.clone(),
            self.playback.current_time,
            self.playback.playback_speed,
            self.dialogs.audio_mixer_dialog.master_volume,
        );
        self.playback.clock_start = Some(Instant::now());
        self.playback.clock_start_time = self.playback.current_time;
    }

    pub fn pause(&mut self) {
        if self.media.active_voiceover.is_some() {
            self.finish_voiceover();
        }
        self.playback.is_playing = false;
        self.playback.playback_speed = 1.0;
        self.playback.clock_start = None;
        self.media.video_engine.streamer.stop();
        self.playback.audio_worker.stop();
        self.playback.audio_player.stop();
        self.playback.audio_mixer.reset_limiter();
        self.playback.vu_state.reset();
    }

    pub fn shuttle_stop(&mut self) {
        self.pause();
        self.set_status("Duraklatıldı (1x)", "Paused (1x)");
    }

    pub fn toggle_snap(&mut self) {
        self.tools.snap_enabled = !self.tools.snap_enabled;
        self.project.timeline.snap_enabled = self.tools.snap_enabled;
        if self.tools.snap_enabled {
            self.set_status("Mıknatıs / Yapışma (N): Açık", "Magnet / Snapping (N): On");
        } else {
            self.set_status(
                "Mıknatıs / Yapışma (N): Kapalı",
                "Magnet / Snapping (N): Off",
            );
        }
    }

    pub fn stop(&mut self) {
        let start_t = self.playback.clock_start_time;
        self.pause();
        if self.preferences.return_playhead_on_stop {
            self.seek(start_t);
        }
    }

    pub fn seek(&mut self, time: f64) {
        let prev_time = self.playback.current_time;
        self.media.video_engine.streamer.stop();
        self.playback.audio_mixer.reset_limiter();
        let dur = self.project.timeline.duration();
        let clamped = time.clamp(0.0, dur.max(0.0));
        self.playback.current_time = clamped;

        if self.playback.is_playing {
            self.playback.audio_player.stop();
            self.playback.audio_worker.start(
                self.project.clone(),
                self.playback.current_time,
                self.playback.playback_speed,
                self.dialogs.audio_mixer_dialog.master_volume,
            );
            self.playback.clock_start = Some(Instant::now());
            self.playback.clock_start_time = self.playback.current_time;
        } else {
            let delta = (clamped - prev_time).abs();
            if dur > 0.0 && delta > 0.002 && delta < 0.35 && clamped < dur {
                // Short 30ms audio scrub snippet during interactive playhead dragging
                let end_t = (clamped + 0.03).min(dur);
                let (mut samples, db_l, db_r) =
                    self.playback
                        .audio_mixer
                        .render_audio_interval(&self.project, clamped, end_t);
                if !samples.is_empty() {
                    let master_vol = self.dialogs.audio_mixer_dialog.master_volume;
                    if (master_vol - 1.0).abs() > 1e-4 {
                        for s in &mut samples {
                            *s = ((*s as f32) * master_vol)
                                .round()
                                .clamp(i16::MIN as f32, i16::MAX as f32)
                                as i16;
                        }
                    }
                    self.playback.vu_state.set_levels(db_l, db_r);
                    self.playback.audio_player.prepare();
                    self.playback.audio_player.write_samples(&samples);
                }
            } else {
                self.playback.audio_player.stop();
            }
        }
    }

    pub fn step_frame(&mut self, delta: i32) {
        self.pause();
        let fps = self.project.timeline.fps.max(1.0);
        let new_t = self.playback.current_time + (delta as f64 / fps);
        self.seek(new_t);
    }

    pub fn shuttle_forward(&mut self) {
        let speeds = [1.0, 2.0, 4.0, 8.0];
        if !self.playback.is_playing || self.playback.playback_speed <= 0.0 {
            self.playback.playback_speed = 1.0;
            self.play();
        } else {
            let next = speeds
                .iter()
                .find(|&&s| s > self.playback.playback_speed + 0.1)
                .copied()
                .unwrap_or(8.0);
            self.playback.playback_speed = next;
            self.playback.audio_worker.update_speed_and_volume(
                self.playback.playback_speed,
                self.dialogs.audio_mixer_dialog.master_volume,
            );
            self.playback.clock_start = Some(Instant::now());
            self.playback.clock_start_time = self.playback.current_time;
        }
        self.status_message = match self.lang() {
            crate::i18n::Language::Turkish => {
                format!("İleri Sarma: {:.0}x", self.playback.playback_speed)
            }
            crate::i18n::Language::English => {
                format!("Shuttle Forward: {:.0}x", self.playback.playback_speed)
            }
        };
    }

    pub fn shuttle_reverse(&mut self) {
        let speeds = [-1.0, -2.0, -4.0, -8.0];
        if !self.playback.is_playing || self.playback.playback_speed >= 0.0 {
            self.playback.playback_speed = -1.0;
            self.play();
        } else {
            let next = speeds
                .iter()
                .find(|&&s| s < self.playback.playback_speed - 0.1)
                .copied()
                .unwrap_or(-8.0);
            self.playback.playback_speed = next;
            self.playback.audio_worker.update_speed_and_volume(
                self.playback.playback_speed,
                self.dialogs.audio_mixer_dialog.master_volume,
            );
            self.playback.clock_start = Some(Instant::now());
            self.playback.clock_start_time = self.playback.current_time;
        }
        self.status_message = match self.lang() {
            crate::i18n::Language::Turkish => {
                format!("Geri Sarma: {:.0}x", self.playback.playback_speed)
            }
            crate::i18n::Language::English => {
                format!("Shuttle Reverse: {:.0}x", self.playback.playback_speed)
            }
        };
    }

    pub fn update_playback_tick(&mut self) {
        if self.playback.is_playing {
            if let Some(start) = self.playback.clock_start {
                // Master clock is derived from the audio sink when active, with wall-clock fallback
                let cur = if let Some(audio_t) = self.playback.audio_worker.audio_clock_time() {
                    audio_t
                } else {
                    let elapsed = start.elapsed().as_secs_f64() * self.playback.playback_speed;
                    self.playback.clock_start_time + elapsed
                };
                let dur = self.project.timeline.duration();

                if dur <= 0.0 {
                    self.playback.current_time = 0.0;
                    self.pause();
                    return;
                }
                if cur >= dur || cur < 0.0 {
                    self.playback.current_time = cur.clamp(0.0, dur);
                    self.pause();
                } else {
                    self.playback.current_time = cur.max(0.0);
                    if let Some((db_l, db_r)) = self.playback.audio_worker.vu_levels() {
                        self.playback.vu_state.set_levels(db_l, db_r);
                    }
                }
            }
        }
        self.playback.vu_state.tick_decay();
    }

    pub fn update_monitor_frame(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let Some(compositor) = &mut self.monitor.gpu_compositor {
            let layers = self.media.video_engine.collect_timeline_layers(
                &self.project,
                self.playback.current_time,
                self.playback.is_playing,
            );
            if layers.is_empty() {
                self.monitor.monitor_gpu_texture_id = None;
                self.monitor.monitor_texture = None;
                self.monitor.last_rendered_monitor_frame = None;
                if self.monitor.scopes_panel.is_open {
                    self.monitor.scopes_panel.clear();
                }
                return;
            }
            if let Some(tex_id) =
                compositor.render_layers(&self.project, &layers, self.playback.current_time, frame)
            {
                self.monitor.monitor_gpu_texture_id = Some(tex_id);
                self.monitor.monitor_texture = None;
                let time_changed =
                    (self.monitor.scopes_panel.last_eval_time - self.playback.current_time).abs()
                        > 1e-4;
                let throttle_ok = !self.playback.is_playing
                    || self.monitor.scopes_panel.last_refresh_instant.elapsed()
                        >= std::time::Duration::from_millis(83);
                if self.monitor.scopes_panel.is_open
                    && (self.monitor.scopes_panel.needs_refresh
                        || self.monitor.scopes_panel.request_grab_still
                        || (time_changed && throttle_ok))
                {
                    if let Some((rgba, rw, rh)) = compositor.readback_fbo_downsampled_rgba() {
                        self.monitor
                            .scopes_panel
                            .update_from_rgba(ctx, &rgba, rw, rh);
                        self.monitor.scopes_panel.last_eval_time = self.playback.current_time;
                        self.monitor.scopes_panel.last_refresh_instant = std::time::Instant::now();
                        self.monitor.last_scope_rgba = Some((rgba, rw, rh));
                    }
                    if self.monitor.scopes_panel.request_grab_still {
                        self.monitor.scopes_panel.request_grab_still = false;
                        if let Some((rgba, rw, rh)) = compositor.readback_fbo_rgba() {
                            self.capture_reference_still(ctx, &rgba, rw, rh);
                        }
                    }
                }
                return;
            }
            log::warn!("GPU Compositor çalışma zamanı hatası; CPU fallback moduna geçiliyor.");
            self.monitor.gpu_compositor = None;
            self.media.video_engine.set_prefer_gpu_yuv(false);
        }

        self.monitor.monitor_gpu_texture_id = None;
        let frame_opt = self.media.video_engine.render_timeline_frame(
            &self.project,
            self.playback.current_time,
            self.playback.is_playing,
        );

        if let Some(frame) = frame_opt {
            let scope_due = !self.playback.is_playing
                || self.monitor.scopes_panel.last_refresh_instant.elapsed()
                    >= std::time::Duration::from_millis(83);
            if self.monitor.scopes_panel.is_open
                && (self.monitor.scopes_panel.needs_refresh
                    || self.monitor.scopes_panel.request_grab_still
                    || (scope_due
                        && (self.monitor.scopes_panel.last_eval_time - self.playback.current_time)
                            .abs()
                            > 1e-4))
            {
                let rw = frame.width();
                let rh = frame.height();
                self.monitor
                    .scopes_panel
                    .update_from_rgba(ctx, frame.as_raw(), rw, rh);
                self.monitor.scopes_panel.last_eval_time = self.playback.current_time;
                self.monitor.scopes_panel.last_refresh_instant = std::time::Instant::now();
                if self.monitor.scopes_panel.request_grab_still {
                    self.monitor.scopes_panel.request_grab_still = false;
                    self.capture_reference_still(ctx, frame.as_raw(), rw, rh);
                }
                self.monitor.last_scope_rgba = Some((frame.as_raw().clone(), rw, rh));
            }
            if let Some(last) = &self.monitor.last_rendered_monitor_frame {
                if std::sync::Arc::ptr_eq(last, &frame) {
                    return;
                }
            }
            self.monitor.last_rendered_monitor_frame = Some(frame.clone());
            let color_image = ColorImage::from_rgba_unmultiplied(
                [frame.width() as usize, frame.height() as usize],
                frame.as_raw(),
            );
            if let Some(tex) = &mut self.monitor.monitor_texture {
                tex.set(color_image, TextureOptions::LINEAR);
            } else {
                self.monitor.monitor_texture =
                    Some(ctx.load_texture("monitor_preview", color_image, TextureOptions::LINEAR));
            }
        } else {
            self.monitor.last_rendered_monitor_frame = None;
            self.monitor.monitor_texture = None;
            if self.monitor.scopes_panel.is_open {
                self.monitor.scopes_panel.clear();
            }
        }
    }

    pub fn capture_reference_still(&mut self, ctx: &egui::Context, rgba: &[u8], w: u32, h: u32) {
        if w == 0 || h == 0 || rgba.len() < (w as usize * h as usize * 4) {
            return;
        }
        let active_clip = self
            .canvas_state
            .selected_clip_pairs
            .first()
            .and_then(|(tr_id, cl_id)| {
                self.project
                    .timeline
                    .get_track_by_id(tr_id)
                    .and_then(|t| t.get_clip_by_id(cl_id))
                    .cloned()
            })
            .or_else(|| {
                self.project
                    .timeline
                    .get_top_visible_video_clip_at(self.playback.current_time)
                    .map(|(_, c)| c.clone())
            });
        self.monitor.scopes_panel.last_frame_rgba =
            Some((rgba[..(w * h * 4) as usize].to_vec(), w, h));
        self.monitor
            .scopes_panel
            .grab_still(ctx, active_clip.as_ref(), self.playback.current_time);
        self.set_status(
            "📷 Referans kare galeriye kaydedildi",
            "📷 Reference still saved to gallery",
        );
    }

    pub fn update_source_monitor_frame(&mut self, ctx: &egui::Context) {
        let Some(ref m_id) = self.monitor.source_state.media_id.clone() else {
            self.monitor.source_state.texture = None;
            return;
        };
        let Some((media_duration, media_type, media_path, media_has_audio)) = self
            .project
            .get_media(m_id)
            .map(|m| (m.duration, m.media_type, m.file_path.clone(), m.has_audio()))
        else {
            self.monitor.source_state.texture = None;
            return;
        };

        if self.monitor.source_state.is_playing {
            let prev_t = self.monitor.source_state.current_time;
            let cur_t = if let Some(start) = self.monitor.source_state.clock_start {
                self.monitor.source_state.clock_start_time + start.elapsed().as_secs_f64()
            } else {
                let now = Instant::now();
                self.monitor.source_state.clock_start = Some(now);
                self.monitor.source_state.clock_start_time = prev_t;
                prev_t + (1.0 / 60.0)
            };

            let end_limit = self
                .monitor
                .source_state
                .mark_out
                .filter(|&mo| mo > self.monitor.source_state.mark_in.unwrap_or(0.0))
                .unwrap_or(media_duration);

            if end_limit > 0.0 && cur_t >= end_limit {
                self.monitor.source_state.current_time =
                    self.monitor.source_state.mark_in.unwrap_or(0.0);
                self.monitor.source_state.is_playing = false;
                self.monitor.source_state.clock_start = None;
                self.playback.audio_player.stop();
                self.playback.vu_state.reset();
            } else {
                self.monitor.source_state.current_time = cur_t;
                if media_has_audio && !self.playback.is_playing {
                    let (mut samples, mut db_l, mut db_r) = self
                        .playback
                        .audio_mixer
                        .render_source_media_interval(&media_path, prev_t, cur_t);
                    let master_vol = self.dialogs.audio_mixer_dialog.master_volume;
                    if (master_vol - 1.0).abs() > 1e-4 {
                        for s in &mut samples {
                            *s = ((*s as f32) * master_vol)
                                .round()
                                .clamp(i16::MIN as f32, i16::MAX as f32)
                                as i16;
                        }
                        if master_vol <= 0.0001 {
                            db_l = -60.0;
                            db_r = -60.0;
                        } else {
                            let gain_db = 20.0 * master_vol.log10();
                            db_l = (db_l + gain_db).clamp(-60.0, 0.0);
                            db_r = (db_r + gain_db).clamp(-60.0, 0.0);
                        }
                    }
                    self.playback.vu_state.set_levels(db_l, db_r);
                    self.playback.audio_player.write_samples(&samples);
                }
            }
            ctx.request_repaint();
        }

        // Poll decoded result from async worker (zero UI blocking)
        if let Some(res) = self.monitor.source_state.decoder.poll_result() {
            if res.id == self.monitor.source_state.decoder.latest_req_id {
                if let Some(frame) = res.frame {
                    let color_image = ColorImage::from_rgba_unmultiplied(
                        [frame.width() as usize, frame.height() as usize],
                        frame.as_raw(),
                    );
                    if let Some(tex) = &mut self.monitor.source_state.texture {
                        tex.set(color_image, TextureOptions::LINEAR);
                    } else {
                        self.monitor.source_state.texture = Some(ctx.load_texture(
                            "source_preview",
                            color_image,
                            TextureOptions::LINEAR,
                        ));
                    }
                    self.monitor.source_state.last_decoded_id = Some(m_id.clone());
                    self.monitor.source_state.last_decoded_time = Some(res.time);
                    ctx.request_repaint();
                }
            }
        }

        let needs_decode = match (
            &self.monitor.source_state.last_decoded_id,
            self.monitor.source_state.last_decoded_time,
        ) {
            (Some(id), Some(t)) => {
                id != m_id || (t - self.monitor.source_state.current_time).abs() > 0.03
            }
            _ => true,
        };

        if needs_decode {
            if media_type == MediaType::Image {
                match image::open(&media_path) {
                    Ok(dyn_img) => {
                        let frame = dyn_img.to_rgba8();
                        let color_image = ColorImage::from_rgba_unmultiplied(
                            [frame.width() as usize, frame.height() as usize],
                            frame.as_raw(),
                        );
                        if let Some(tex) = &mut self.monitor.source_state.texture {
                            tex.set(color_image, TextureOptions::LINEAR);
                        } else {
                            self.monitor.source_state.texture = Some(ctx.load_texture(
                                "source_preview",
                                color_image,
                                TextureOptions::LINEAR,
                            ));
                        }
                    }
                    Err(e) => {
                        log::warn!("Source monitor image decode failed ({media_path}): {e}");
                    }
                }
                self.monitor.source_state.last_decoded_id = Some(m_id.clone());
                self.monitor.source_state.last_decoded_time =
                    Some(self.monitor.source_state.current_time);
            } else if media_type == MediaType::Video {
                self.monitor
                    .source_state
                    .decoder
                    .request_seek(&media_path, self.monitor.source_state.current_time);
            }
        }
    }

    pub fn render_fullscreen_monitor(&mut self, ctx: &egui::Context) {
        // Exit shortcuts
        if ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::F11)) {
            self.monitor.is_monitor_fullscreen = false;
            return;
        }

        // Space to toggle play/pause
        if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            self.toggle_play();
        }
        // Left / Right arrow for frame step
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
            let fps = self.project.timeline.fps.max(1.0);
            self.seek((self.playback.current_time - 1.0 / fps).max(0.0));
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
            let fps = self.project.timeline.fps.max(1.0);
            let dur = self.project.timeline.duration();
            self.seek((self.playback.current_time + 1.0 / fps).min(dur));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::BLACK))
            .show(ctx, |ui| {
                let avail_rect = ui.available_rect_before_wrap();
                let ar = (self.project.timeline.width as f32
                    / self.project.timeline.height.max(1) as f32)
                    .clamp(0.2, 5.0);

                let monitor_bounds = Rect::from_min_max(
                    avail_rect.min,
                    Pos2::new(
                        avail_rect.max.x.max(avail_rect.min.x + 1.0),
                        (avail_rect.max.y - 56.0).max(avail_rect.min.y + 1.0),
                    ),
                );

                let video_rect = {
                    let w = monitor_bounds.width().max(1.0);
                    let h = monitor_bounds.height().max(1.0);
                    let (vw, vh) = if w / h > ar { (h * ar, h) } else { (w, w / ar) };
                    Rect::from_center_size(monitor_bounds.center(), Vec2::new(vw, vh))
                };

                let painter = ui.painter();

                let active_tex_id = self
                    .monitor
                    .monitor_gpu_texture_id
                    .or_else(|| self.monitor.monitor_texture.as_ref().map(|t| t.id()));

                if let Some(tex_id) = active_tex_id {
                    painter.image(
                        tex_id,
                        video_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    painter.rect_filled(video_rect, 0.0, Color32::from_rgb(12, 12, 16));
                    painter.text(
                        video_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        if self.playback.is_playing {
                            "Oynatılıyor..."
                        } else {
                            "Önizleme Yükleniyor..."
                        },
                        egui::FontId::proportional(14.0),
                        Color32::from_rgb(0x80, 0x80, 0x90),
                    );
                }

                // Render active subtitles / motion title overlays in fullscreen
                let active_overlays = self.collect_active_text_overlays();
                crate::monitor::draw_text_overlays_on_rect(painter, video_rect, &active_overlays);

                // Double click on screen toggles fullscreen
                let screen_resp = ui.interact(
                    avail_rect,
                    ui.id().with("fs_bg_interact"),
                    egui::Sense::click(),
                );
                if screen_resp.double_clicked() {
                    self.monitor.is_monitor_fullscreen = false;
                }

                // Top Exit Badge
                let exit_btn_rect = Rect::from_min_size(
                    Pos2::new(avail_rect.max.x - 180.0, avail_rect.min.y + 12.0),
                    Vec2::new(168.0, 28.0),
                );
                let is_hover_top = ui.rect_contains_pointer(exit_btn_rect.expand(20.0));
                let badge_alpha = if is_hover_top { 240 } else { 140 };

                painter.rect_filled(
                    exit_btn_rect,
                    6.0,
                    Color32::from_rgba_unmultiplied(20, 20, 28, badge_alpha),
                );
                painter.text(
                    exit_btn_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "ESC / F11: Tam Ekrandan Çık",
                    egui::FontId::proportional(11.0),
                    Color32::from_rgb(220, 225, 235),
                );
                let exit_resp = ui.interact(
                    exit_btn_rect,
                    ui.id().with("fs_exit_btn"),
                    egui::Sense::click(),
                );
                if exit_resp.clicked() {
                    self.monitor.is_monitor_fullscreen = false;
                }

                // Bottom floating transport bar
                let bar_rect = Rect::from_min_max(
                    Pos2::new(avail_rect.min.x, avail_rect.max.y - 52.0),
                    avail_rect.max,
                );
                painter.rect_filled(
                    bar_rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(14, 16, 22, 230),
                );

                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(bar_rect), |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.add_space(16.0);
                        let play_sym = if self.playback.is_playing {
                            "⏸"
                        } else {
                            "▶"
                        };
                        let btn_play = egui::Button::new(
                            RichText::new(play_sym)
                                .size(15.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(0xe0, 0x7a, 0x38))
                        .min_size(Vec2::new(34.0, 26.0));
                        if ui.add(btn_play).clicked() {
                            self.toggle_play();
                        }

                        let btn_prev = egui::Button::new(RichText::new("⏴").size(12.0))
                            .fill(Color32::from_rgb(0x24, 0x24, 0x30))
                            .min_size(Vec2::new(26.0, 24.0));
                        if ui.add(btn_prev).on_hover_text("1 Kare Geri").clicked() {
                            let fps = self.project.timeline.fps.max(1.0);
                            self.seek((self.playback.current_time - 1.0 / fps).max(0.0));
                        }

                        let btn_next = egui::Button::new(RichText::new("⏵").size(12.0))
                            .fill(Color32::from_rgb(0x24, 0x24, 0x30))
                            .min_size(Vec2::new(26.0, 24.0));
                        if ui.add(btn_next).on_hover_text("1 Kare İleri").clicked() {
                            let fps = self.project.timeline.fps.max(1.0);
                            let dur = self.project.timeline.duration();
                            self.seek((self.playback.current_time + 1.0 / fps).min(dur));
                        }

                        ui.add_space(8.0);
                        let total_dur = self.project.timeline.duration().max(0.1);
                        let cur_tc = trim_core::time::seconds_to_timecode(
                            self.playback.current_time,
                            self.project.timeline.fps,
                        );
                        let tot_tc = trim_core::time::seconds_to_timecode(
                            total_dur,
                            self.project.timeline.fps,
                        );
                        ui.label(
                            RichText::new(format!("{} / {}", cur_tc, tot_tc))
                                .monospace()
                                .size(12.0)
                                .color(Color32::from_rgb(0xe0, 0x85, 0x38)),
                        );

                        ui.add_space(12.0);
                        let mut seek_t = self.playback.current_time;
                        let slider = egui::Slider::new(&mut seek_t, 0.0..=total_dur)
                            .show_value(false)
                            .trailing_fill(true);
                        let slider_resp = ui.add_sized([ui.available_width() - 80.0, 18.0], slider);
                        if slider_resp.changed() {
                            self.seek(seek_t);
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(16.0);
                            let btn_exit = egui::Button::new(RichText::new("⛶").size(14.0))
                                .fill(Color32::from_rgb(0x28, 0x28, 0x34))
                                .min_size(Vec2::new(30.0, 24.0));
                            if ui
                                .add(btn_exit)
                                .on_hover_text("Tam Ekrandan Çık (F11)")
                                .clicked()
                            {
                                self.monitor.is_monitor_fullscreen = false;
                            }
                        });
                    });
                });
            });
    }

    /// Undoes the last timeline command and invalidates playback caches.
    pub fn perform_undo(&mut self) {
        if let Ok(true) = self.undo_stack.undo(&mut self.project.timeline) {
            self.canvas_state
                .selected_clip_pairs
                .retain(|(tr_id, cl_id)| {
                    self.project
                        .timeline
                        .get_track_by_id(tr_id)
                        .and_then(|t| t.get_clip_by_id(cl_id))
                        .is_some()
                });
            self.media.video_engine.clear_cache();
            self.playback.audio_mixer.clear_cache();
            self.monitor.last_rendered_monitor_frame = None;
            self.media.last_rendered_dirty = true;
            self.monitor.scopes_panel.mark_dirty();
            self.project.mark_dirty();
            if self.playback.is_playing {
                self.playback.audio_worker.start(
                    self.project.clone(),
                    self.playback.current_time,
                    self.playback.playback_speed,
                    self.dialogs.audio_mixer_dialog.master_volume,
                );
            }
        }
    }

    /// Redoes the last undone timeline command and invalidates playback caches.
    pub fn perform_redo(&mut self) {
        if let Ok(true) = self.undo_stack.redo(&mut self.project.timeline) {
            self.canvas_state
                .selected_clip_pairs
                .retain(|(tr_id, cl_id)| {
                    self.project
                        .timeline
                        .get_track_by_id(tr_id)
                        .and_then(|t| t.get_clip_by_id(cl_id))
                        .is_some()
                });
            self.media.video_engine.clear_cache();
            self.playback.audio_mixer.clear_cache();
            self.monitor.last_rendered_monitor_frame = None;
            self.media.last_rendered_dirty = true;
            self.monitor.scopes_panel.mark_dirty();
            self.project.mark_dirty();
            if self.playback.is_playing {
                self.playback.audio_worker.start(
                    self.project.clone(),
                    self.playback.current_time,
                    self.playback.playback_speed,
                    self.dialogs.audio_mixer_dialog.master_volume,
                );
            }
        }
    }
}
