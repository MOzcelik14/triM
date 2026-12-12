//! Asynchronous native file dialog threading bridge using `std::thread` and `rfd::AsyncFileDialog`.

use crate::dialogs::PendingCloseAction;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDialogMode {
    PickFile,
    SaveFile,
    PickFolder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDialogFilter {
    pub name: String,
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDialogConfig {
    pub title: String,
    pub default_file_name: Option<String>,
    pub filters: Vec<FileDialogFilter>,
    pub mode: FileDialogMode,
}

impl FileDialogConfig {
    pub fn pick_file(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            default_file_name: None,
            filters: Vec::new(),
            mode: FileDialogMode::PickFile,
        }
    }

    pub fn save_file(title: impl Into<String>, default_file_name: Option<String>) -> Self {
        Self {
            title: title.into(),
            default_file_name,
            filters: Vec::new(),
            mode: FileDialogMode::SaveFile,
        }
    }

    pub fn pick_folder(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            default_file_name: None,
            filters: Vec::new(),
            mode: FileDialogMode::PickFolder,
        }
    }

    pub fn add_filter(mut self, name: impl Into<String>, extensions: &[&str]) -> Self {
        self.filters.push(FileDialogFilter {
            name: name.into(),
            extensions: extensions.iter().map(|s| (*s).to_string()).collect(),
        });
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDialogRequest {
    OpenProject,
    SaveProject {
        after_save: Option<PendingCloseAction>,
    },
    SaveProjectAs,
    BundleProject {
        default_folder_name: String,
    },
    ImportSubtitles,
    ExportSubtitles {
        srt_text: String,
        entry_count: usize,
    },
    ExportEdl {
        edl_text: String,
    },
    ExportFcpxml {
        xml_text: String,
    },
    ImportInterchange,
    ImportMedia,
    SelectExportOutput,
    SelectCustomLut {
        clip_id: String,
    },
    SelectCustomFont {
        clip_id: String,
    },
    ExportCubeLut {
        cube_text: String,
        clip_name: String,
    },
    RelinkFolder,
    RelinkSingleMedia {
        media_id: String,
    },
    ExportCurrentFrame {
        frame: std::sync::Arc<image::RgbaImage>,
        default_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDialogResponse {
    pub request: FileDialogRequest,
    pub path: Option<PathBuf>,
}

#[derive(Default)]
pub struct FileDialogBridge {
    pending_rx: Option<Receiver<FileDialogResponse>>,
    pending_launch: Option<(FileDialogRequest, FileDialogConfig)>,
    pending_future: Option<Pin<Box<dyn Future<Output = FileDialogResponse>>>>,
    completed_early: Option<FileDialogResponse>,
}

impl std::fmt::Debug for FileDialogBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileDialogBridge")
            .field("is_pending", &self.is_pending())
            .finish()
    }
}

impl Clone for FileDialogBridge {
    fn clone(&self) -> Self {
        Self {
            pending_rx: None,
            pending_launch: None,
            pending_future: None,
            completed_early: None,
        }
    }
}

struct EguiRepaintWaker(egui::Context);

impl Wake for EguiRepaintWaker {
    fn wake(self: Arc<Self>) {
        self.0.request_repaint();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.request_repaint();
    }
}

impl FileDialogBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_pending(&self) -> bool {
        self.pending_rx.is_some()
            || self.pending_launch.is_some()
            || self.pending_future.is_some()
            || self.completed_early.is_some()
    }

    pub fn open(&mut self, request: FileDialogRequest, config: FileDialogConfig) -> bool {
        if self.is_pending() {
            return false;
        }
        self.pending_launch = Some((request, config));
        true
    }

    /// Launches a queued native file dialog with `frame` bound as its parent window.
    /// Binding the parent window ensures XDG Desktop Portal / macOS / Windows modal dialogs
    /// attach properly and appear in the foreground above the application window.
    pub fn launch_pending_with_parent(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some((request, config)) = self.pending_launch.take() else {
            return;
        };

        let mut dlg = rfd::AsyncFileDialog::new()
            .set_title(&config.title)
            .set_parent(frame);
        if let Some(ref fname) = config.default_file_name {
            dlg = dlg.set_file_name(fname);
        }
        for filter in &config.filters {
            let ext_refs: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
            dlg = dlg.add_filter(&filter.name, &ext_refs);
        }

        let mut fut: Pin<Box<dyn Future<Output = FileDialogResponse>>> = match config.mode {
            FileDialogMode::PickFile => Box::pin(async move {
                let path = dlg.pick_file().await.map(|fh| fh.path().to_path_buf());
                FileDialogResponse { request, path }
            }),
            FileDialogMode::SaveFile => Box::pin(async move {
                let path = dlg.save_file().await.map(|fh| fh.path().to_path_buf());
                FileDialogResponse { request, path }
            }),
            FileDialogMode::PickFolder => Box::pin(async move {
                let path = dlg.pick_folder().await.map(|fh| fh.path().to_path_buf());
                FileDialogResponse { request, path }
            }),
        };

        let waker = Waker::from(Arc::new(EguiRepaintWaker(ctx.clone())));
        let mut task_cx = Context::from_waker(&waker);
        match fut.as_mut().poll(&mut task_cx) {
            Poll::Ready(resp) => {
                self.completed_early = Some(resp);
                ctx.request_repaint();
            }
            Poll::Pending => {
                self.pending_future = Some(fut);
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
    }

    pub fn open_with_runner<F>(&mut self, request: FileDialogRequest, runner: F) -> bool
    where
        F: FnOnce() -> Option<PathBuf> + Send + 'static,
    {
        if self.is_pending() {
            return false;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending_rx = Some(rx);

        #[cfg(target_os = "macos")]
        {
            let path = runner();
            let _ = tx.send(FileDialogResponse { request, path });
        }

        #[cfg(not(target_os = "macos"))]
        std::thread::spawn(move || {
            let path = runner();
            let _ = tx.send(FileDialogResponse { request, path });
        });

        true
    }

    pub fn poll(&mut self) -> Option<FileDialogResponse> {
        self.poll_with_waker(Waker::noop())
    }

    pub fn poll_with_ctx(&mut self, ctx: &egui::Context) -> Option<FileDialogResponse> {
        let waker = Waker::from(Arc::new(EguiRepaintWaker(ctx.clone())));
        self.poll_with_waker(&waker)
    }

    fn poll_with_waker(&mut self, waker: &Waker) -> Option<FileDialogResponse> {
        if let Some(resp) = self.completed_early.take() {
            return Some(resp);
        }

        if let Some(fut) = self.pending_future.as_mut() {
            let mut task_cx = Context::from_waker(waker);
            match fut.as_mut().poll(&mut task_cx) {
                Poll::Ready(resp) => {
                    self.pending_future = None;
                    return Some(resp);
                }
                Poll::Pending => return None,
            }
        }

        let rx = self.pending_rx.as_ref()?;
        match rx.try_recv() {
            Ok(resp) => {
                self.pending_rx = None;
                Some(resp)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending_rx = None;
                None
            }
        }
    }
}
