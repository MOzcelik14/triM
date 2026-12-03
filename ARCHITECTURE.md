# triM Architecture Specification

`triM` is a non-linear video editor (NLE) written in Rust (2021 edition). It renders its user interface directly via immediate-mode `egui`/`eframe` over an OpenGL (`glow`) backend on Wayland/X11/Windows/macOS, composites preview frames on the GPU (`trim-render`) with automatic CPU fallback, and delegates media decoding, audio mixing, waveform generation, thumbnail extraction, and export to isolated background worker threads powered natively by **prisM-Engine** (`prism_backend.rs` / `prism_export.rs`) with automatic `ffmpeg`/`ffprobe`/`pw-cat` subprocess fallback.

---

## 1. Threading & Data Flow Topology

The UI render loop (`eframe::App::update`) executes strictly on the main thread and is prohibited from performing synchronous disk I/O, blocking IPC, or direct subprocess spawning. All heavy media operations are decoupled via non-blocking `std::sync::mpsc` channels and shared bounded caches.

```text
+-----------------------------------------------------------------------------------+
| MAIN THREAD (trim-ui / eframe::App::update)                                       |
|                                                                                   |
|  +------------------+   +-------------------+   +------------------------------+  |
|  | Timeline Canvas  |   | Source / Program  |   | Media Bin & Inspector        |  |
|  | (Waveform poll)  |   | Monitors (GL Tex) |   | (Thumbnail poll, Commands)   |  |
|  +--------+---------+   +---------+---------+   +--------------+---------------+  |
|           |                       |                            |                  |
|           | try_recv / RwLock     | try_recv / RwLock          | try_recv         |
+-----------+-----------------------+----------------------------+------------------+
            |                       |                            |
            v                       v                            v
+-----------------------------------------------------------------------------------+
| BOUNDED MEMORY LAYER (trim-core::lru::LruCache)                                   |
|                                                                                   |
|  * VideoEngine.frame_cache: Arc<RwLock<LruCache<(String, u64), Arc<RgbaImage>>>>  |
|    (Capacity: 300 decoded preview frames, incremental LRU eviction)               |
|  * VideoFrameDecoder.frame_cache: LruCache<(String, u64), RgbaImage>              |
|    (Capacity: 150 scrub frames)                                                   |
|  * AudioMixer.pcm_cache: LruCache<String, PcmAudioBuffer> (48 kHz [i16; 2] 10s chunks) |
|    (Byte-bounded LRU: default 512 MB / configurable; 10s windowed chunk keys)        |
|  * WaveformGenerator.cache: Arc<Mutex<HashMap<String, Arc<WaveformData>>>>        |
+-----------+-----------------------+----------------------------+------------------+
            ^                       ^                            ^
            | mpsc::Sender          | mpsc::Sender               | mpsc::Sender
+-----------+-----------------------+----------------------------+------------------+
| BACKGROUND WORKER THREADS (trim-media / trim-export)                              |
|                                                                                   |
|  +--------------------+  +------------------------+  +-------------------------+  |
|  | Waveform Worker    |  | PlaybackStreamer &     |  | Thumbnail Worker &      |  |
|  | Thread             |  | HotDecoderPool (LRU 4) |  | Export / Proxy Workers  |  |
|  +---------+----------+  +-----------+------------+  +------------+------------+  |
|            |                         |                            |               |
|            v                         v                            v               |
|  +-----------------------------------------------------------------------------+  |
|  | NATIVE MEDIA LAYER (prisM-Engine: media-core/audio/video/codecs/engine)     |  |
|  |  * Zero-FFmpeg probe, seek, and plain MP4 export for supported codecs       |  |
|  +-----------------------------------------------------------------------------+  |
|            | (automatic fallback for unsupported formats / complex FX)            |
|            v                                                                      |
|  +-----------------------------------------------------------------------------+  |
|  | RAII SUBPROCESS LAYER (trim-media::ffmpeg::ChildGuard)                      |  |
|  |                                                                             |  |
|  |  * ffmpeg (rawvideo RGBA pipe, s16le PCM pipe, filter_complex export)       |  |
|  |  * ffprobe (JSON stream/container metadata inspection)                      |  |
|  |  * pw-cat / paplay / aplay / ffplay (low-latency PCM audio with hot-swap)   |  |
|  |  * Drop implementation guarantees SIGKILL + wait() reaping on scope exit    |  |
|  +-----------------------------------------------------------------------------+  |
+-----------------------------------------------------------------------------------+
```

---

## 2. Workspace Crate Responsibilities

The workspace consists of 9 crates arranged in a strict directed acyclic dependency graph (DAG), enforced in CI by `scripts/check-boundaries`:

### `trim-core`
- **Role:** Foundational data structures, domain models, and zero-dependency utilities.
- **Contents:** `Project`, `Timeline`, `Track` (`Video` / `Audio`, `AudioBus` submix routing, `AudioBusGains`), `Clip` (`TransitionKind`), `MediaItem`, `KeyframeTrack` (`Interpolation` curves), `Marker`, `color/` (`presets.rs`, `curves_and_hsl.rs`), `time.rs` (`FrameRate`, `RationalTime`, SMPTE Drop-Frame/NDF timecodes), `interchange.rs` (EDL, FCPXML, OpenTimelineIO `.otio`, YouTube/FFmetadata chapters), `keymap.rs` (31-action `KeymapConfig`), `preferences.rs` (`ProxyMode`), subtitle parsers (`SRT`/`VTT`), XDG path resolution, and the arena-backed `LruCache<K, V>`.
- **Constraints:** Contains no UI, subprocess, or hardware I/O logic. All state types implement `serde::Serialize` and `serde::Deserialize`.

### `trim-commands`
- **Role:** Deterministic state mutation and Undo/Redo history management.
- **Contents:** `Command` trait (`execute`, `undo`, `description`), `CommandHistory` stack, and concrete command implementations (`AddClipCommand`, `MoveClipCommand`, `SplitClipCommand`, `RippleDeleteCommand`, `RollTrimCommand`, `SlideTrimCommand`, `ChangeClipSpeedCommand`, etc.).
- **Constraints:** Operates exclusively on `&mut trim_core::project::Project`. Every user-initiated timeline or inspector edit is encapsulated as a reversible command.

### `trim-timeline`
- **Role:** Stateless timeline geometry and editing algorithms.
- **Contents:** Playhead splitting (`split_at_playhead`), magnetic snapping point discovery (`find_edit_points`), track lock validation, and multi-track synchronization helpers.
- **Constraints:** Depends only on `trim-core` and `trim-commands`.

### `trim-project`
- **Role:** Project persistence, crash recovery, and portable archiving.
- **Contents:** JSON project serialization (`.trim`), strict atomic writes with `.trim.bak` backup rotation (`write_atomic`), versioned `.autosave.trim` snapshot management (`AutosaveManager::list_snapshots`), crash recovery lockfiles, and portable project bundling.
- **Constraints:** Depends on `trim-core`.

### `trim-media`
- **Role:** Native **prisM-Engine** media integration, subprocess orchestration, audio DSP/mixing, and background analysis workers.
- **Contents:**
  - `prism_backend.rs`: Strangler-pattern adapter to `prisM-Engine` (`media-core`, `media-audio`, `media-video`, `media-codecs`, `media-engine`) for zero-FFmpeg container probing (`MP4`/`MOV`/`MKV`/`WebM`) and frame-accurate seeking.
  - `ffmpeg.rs`: Binary resolution (`ffmpeg`, `ffprobe`), runtime hwaccel probing (`vaapi`, `cuda`, `qsv`, `amf`, `videotoolbox`, `vulkan`), `ChildGuard`, and `TrackedChildPool`.
  - `video/` (`mod.rs`, `engine.rs`, `streamer.rs`, `compositor.rs`, `lut.rs`): `VideoEngine` (`ProxyMode`), `PlaybackStreamer`, `ReversePlaybackStreamer`, `PersistentSeekDecoder`, 4-slot LRU `HotDecoderPool`, `FrameBufferPool`, and software compositing fallback.
  - `audio/` (`mod.rs`, `mixer.rs`, `player.rs`, `worker.rs`): 48 kHz 16-bit stereo `AudioMixer` with 10-second windowed chunk caching, `AudioBus` submix routing, 6-band EQ, lookahead brickwall limiter, and `AudioStreamPlayer` with automatic hot-swap device recovery.
  - `thumbnail.rs`, `waveform.rs`, `proxy.rs`, `scene_detect.rs`, `silence_detect.rs`, `transcribe.rs`, `voiceover.rs`, `screen_record.rs`: Background media processing pipelines.

### `trim-render`
- **Role:** Hardware-accelerated OpenGL 3.3 / GLES 3.0 preview compositor.
- **Contents:** `GpuCompositor` (`lib.rs`, `shaders.rs`, `uniforms.rs`) supporting multi-layer affine transforms, 11 blend modes, vector masks, Chroma Key, Lift/Gamma/Gain color wheels, `.cube` 3D LUTs, baked 17×17×17 3D LUTs for adjustment-layer custom/HSL curves, and double-buffered OpenGL `PIXEL_PACK_BUFFER` (PBO) DMA readback for real-time scopes.

### `trim-export`
- **Role:** Offline rendering, persistent render queue, and NLE interchange parsing/generation.
- **Contents:**
  - `prism_export.rs`: Native MP4 export path via `prisM-Engine` (`ExportSession`) for plain single/multi-clip cuts without spawning FFmpeg.
  - `filtergraph/`: Compiles complex `trim-core::Project` timelines into `ffmpeg -filter_complex` graphs (including `xfade`/`acrossfade` transition parity and optional `-map_metadata 0` preservation) and parses `ffmpeg -progress pipe:1`.
  - `queue.rs`: Sequential `RenderQueue` with atomic `render_queue.json` disk persistence.
  - `edl.rs` & `fcpxml.rs`: CMX 3600 EDL, FCPXML v1.9, and OpenTimelineIO (`.otio`) interchange support.

### `trim-ui`
- **Role:** Immediate-mode GUI state machine and OpenGL texture presentation.
- **Contents:**
  - `app.rs`: `TrimApp` organized into modular sub-structs (`PlaybackState`, `MediaPipeline`, `TimelineToolState`, `MonitorUiState`, `DialogHub`, `ExportHub`, `PersistenceState`, `BackgroundTaskHub`, `PasteAttributesState`) plus `WorkspaceLayout` (`Edit`, `Color`, `Audio`).
  - `app/`: `playback.rs`, `project_io.rs`, `media_actions.rs`, `timeline_actions/`, `dialogs_dispatch.rs`, `background_poll.rs`, `shortcuts.rs`, `top_header.rs`, `timeline_panel.rs`, `side_panels.rs`.
  - Localized (`i18n.rs` TR/EN) widgets & dialogs: `canvas/`, `inspector/` (including Multi-Keyframe Graph Editor), `media_bin/`, `monitor/`, `scopes_panel.rs`, `toolbar.rs`, and `dialogs/` (including `RecoveryDialog` snapshot browser).

### `trim-app`
- **Role:** Binary entrypoint (`trim`).
- **Contents:** CLI argument parsing (opening `.trim` files from command line), logger initialization (`env_logger`), window icon generation, and `eframe::run_native` bootstrap.

---

## 3. Memory Management Strategy

Unbounded caching of decoded video frames and raw PCM audio buffers rapidly exhausts system RAM in NLE workloads. `triM` enforces deterministic memory ceilings via `trim_core::lru::LruCache`:

1. **Arena-Backed Doubly Linked List (`LruCache<K, V>`):**
   - Implemented without `unsafe` pointers using a `Vec<Node<K, V>>` arena, free-list index recycling, and a `HashMap<K, usize>` lookup table.
   - Provides $O(1)$ insertion, lookup, promotion, and least-recently-used eviction.
   - Supports dual bounds: maximum entry count (`max_entries`) and maximum cumulative byte size (`max_bytes`).

2. **Windowed PCM Audio Cache Ceiling (512 MB default):**
   - `AudioMixer.pcm_cache` decodes source audio streams into 10-second chunks (`AUDIO_CHUNK_SECS = 10.0`) of 48 kHz 16-bit stereo PCM (`[i16; 2]`, `~1.92 MB` per 10s chunk) keyed by `"<path>#chunk:<idx>"`, keeping long-form playback RAM usage bounded.
   - Each entry's byte footprint (`samples.len() * 4`) is tracked upon insertion; when total cached PCM data exceeds `max_bytes` (default `512 MB`, configurable via Preferences), the least recently accessed chunks are evicted.

3. **Incremental Video Frame Eviction:**
   - `VideoEngine.frame_cache` stores `Arc<RgbaImage>` preview frames (640x360 RGBA = ~921.6 KB per frame) capped at 300 entries (~276 MB max).
   - `VideoFrameDecoder.frame_cache` is capped at 150 entries (~138 MB max).
   - Bulk `HashMap::clear()` calls are strictly avoided to prevent sudden frame drops during playback and allocator fragmentation churn. When full, inserting a new frame evicts only the single oldest frame.

---

## 4. Subprocess & RAII Safety (`ChildGuard`)

All external media processes (`ffmpeg`, `ffprobe`, `pw-cat`, `aplay`, `paplay`, `parecord`, `ffplay`) are spawned through `trim_media::ffmpeg::create_command`, which strips conflicting library paths (`LD_LIBRARY_PATH`, `LIBGL_DRIVERS_PATH`) injected by sandboxed environments.

Long-running and streaming subprocesses (`PlaybackStreamer` forward & reverse decoders in `trim-media/src/video.rs`, single-frame decoder in `video.rs`, `AudioStreamPlayer` sink in `audio.rs`, `ScreenRecorder`, `VoiceoverRecorder`, and `ExportRunner`) are wrapped in `ChildGuard`:

```rust
pub struct ChildGuard {
    child: Option<Child>,
    exit_status: Option<ExitStatus>,
}
```

Short-lived synchronous probes (`FFprobeAnalyzer`, `detect_available_encoders`, `whisper` CLI invocation, and bounded waveform/thumbnail extractors) use `Command::output()` with bounded I/O and exit-status checks.

- **Panic Policy (`panic = "unwind"`):** Root `Cargo.toml` configures `panic = "unwind"` in `[profile.release]` specifically so `ChildGuard::drop` executes on panic and terminates active FFmpeg/audio child processes without leaving orphan processes behind.
- **Lifecycle Guarantee:** When `ChildGuard` goes out of scope (whether by normal completion, early `Result` return, channel disconnection, or thread panic), its `Drop` implementation invokes `child.kill()` followed immediately by `child.wait()`.
- **Zombie Prevention:** Reaping the process via `wait()` ensures the OS kernel process table never accumulates defunct `<zombie>` `ffmpeg` or `pw-cat` processes during rapid timeline scrubbing or repeated play/pause toggling.
- **Status Inspection:** `ChildGuard::wait()` and `ChildGuard::try_wait()` cache the resulting `ExitStatus` in `exit_status`, allowing callers to inspect process termination codes idempotently even after the underlying handle has been reaped.
- **Export cancel path (`trim-export/src/runner.rs`):** the export `ChildGuard` lives in an `Arc<Mutex<Option<ChildGuard>>>` shared with a `CancelWatcher` thread that polls the cancel flag every 50 ms and kills FFmpeg even while the export thread is blocked reading the `-progress` pipe. `CancelWatcher::drop` always raises its `done` flag and joins, so the watcher terminates on every exit path (normal, early return, or panic/unwind); once it ends, the last `Arc` to the guard is released and `ChildGuard::drop` kills and reaps FFmpeg. A cancelled export deletes its partial output file.
- **Recorders:** `VoiceoverRecorder` and `ScreenRecorder` hold `Option<ChildGuard>`. `stop()` still writes `q\n` to stdin and waits (1 s / 2 s) before killing; `Drop` waits 500 ms, then the guard kills and reaps.
- **Detached launchers:** the only bare `Command::spawn()` calls outside `ChildGuard::spawn` are the OS file-manager launchers (`xdg-open` / `open` / `explorer`) in `trim-ui/src/app/dialogs_dispatch.rs`; their short-lived child is reaped by a tiny helper thread (`open_folder_detached`) so it never becomes a zombie.
- **Tests:** Linux-only tests drop/cancel the recorders and assert `/proc/<pid>` disappears; `trim-export/tests/cancel_test.rs` cancels a real slow FFmpeg export and asserts no process mentioning the output path remains and the partial file is gone; a unit test panics the export thread and asserts the watcher ends and the child dies.
