//! Audio waveform peak extraction, background worker pooling, and disk caching.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use trim_core::lru::LruCache;

const MAX_WAVEFORM_CACHE_ENTRIES: usize = 64;
type WaveformPeaks = Arc<Vec<[f32; 2]>>;

#[derive(Clone)]
pub struct WaveformGenerator {
    pub cache_dir: PathBuf,
    pub points_per_second: u32,
    memory_cache: Arc<Mutex<LruCache<String, WaveformPeaks>>>,
    req_tx: Sender<PathBuf>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    failed_paths: Arc<Mutex<HashSet<String>>>,
}

impl std::fmt::Debug for WaveformGenerator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaveformGenerator")
            .field("cache_dir", &self.cache_dir)
            .field("points_per_second", &self.points_per_second)
            .finish_non_exhaustive()
    }
}

impl Default for WaveformGenerator {
    fn default() -> Self {
        let c_dir = trim_core::paths::cache_dir().join("waveforms");
        Self::new(c_dir, 100)
    }
}

impl WaveformGenerator {
    pub fn new(cache_dir: PathBuf, points_per_second: u32) -> Self {
        let (req_tx, req_rx) = channel::<PathBuf>();
        let memory_cache = Arc::new(Mutex::new(LruCache::new(
            MAX_WAVEFORM_CACHE_ENTRIES,
            64 * 1024 * 1024,
        )));
        let req_rx = Arc::new(Mutex::new(req_rx));
        let in_flight = Arc::new(Mutex::new(HashSet::<String>::new()));
        let failed_paths = Arc::new(Mutex::new(HashSet::<String>::new()));

        // Bounded worker pool (2 concurrent workers)
        let num_workers = 2usize;
        for w_idx in 0..num_workers {
            let rx = req_rx.clone();
            let mem_clone = memory_cache.clone();
            let in_flight_worker = in_flight.clone();
            let failed_worker = failed_paths.clone();
            let cache_dir_clone = cache_dir.clone();

            if let Err(e) = std::thread::Builder::new()
                .name(format!("waveform-worker-{}", w_idx))
                .spawn(move || loop {
                    let path = {
                        let Ok(lock) = rx.lock() else { break };
                        match lock.recv() {
                            Ok(p) => p,
                            Err(_) => break,
                        }
                    };
                    let path_str = path.to_string_lossy().to_string();
                    let cache_path =
                        get_cache_path_static(&cache_dir_clone, &path, points_per_second);
                    let peaks_opt = extract_and_cache_waveform(
                        &cache_dir_clone,
                        &cache_path,
                        &path,
                        points_per_second,
                    );
                    if let Some(peaks) = peaks_opt {
                        if let Ok(mut mc) = mem_clone.lock() {
                            mc.insert(path_str.clone(), Arc::new(peaks));
                        }
                    } else if let Ok(mut failed) = failed_worker.lock() {
                        failed.insert(path_str.clone());
                    }
                    if let Ok(mut set) = in_flight_worker.lock() {
                        set.remove(&path_str);
                    }
                })
            {
                log::error!("Failed to spawn waveform worker thread #{}: {}", w_idx, e);
            }
        }

        Self {
            cache_dir,
            points_per_second,
            memory_cache,
            req_tx,
            in_flight,
            failed_paths,
        }
    }

    pub fn get_cache_path(&self, file_path: &Path) -> PathBuf {
        get_cache_path_static(&self.cache_dir, file_path, self.points_per_second)
    }

    /// Retrieves cached waveform or queues background extraction without blocking the UI thread.
    /// Returns `Some(peaks)` immediately if already in RAM or on disk, or `None` while extracting.
    pub fn get_waveform<P: AsRef<Path>>(&self, file_path: P) -> Option<Arc<Vec<[f32; 2]>>> {
        let path = file_path.as_ref();
        let path_str = path.to_string_lossy().to_string();

        // 1. Instant RAM lookup (0 ms, O(1) Arc clone)
        if let Ok(mut cache) = self.memory_cache.lock() {
            if let Some(peaks) = cache.get(&path_str) {
                return Some(Arc::clone(peaks));
            }
        }

        if let Ok(failed) = self.failed_paths.lock() {
            if failed.contains(&path_str) {
                return None;
            }
        }

        if !path.is_file() {
            return None;
        }

        // 2. Fast disk cache read (a few KB)
        let cache_path = self.get_cache_path(path);
        if cache_path.is_file() {
            if let Ok(data) = fs::read(&cache_path) {
                if data.len() % 8 == 0 && !data.is_empty() {
                    let mut peaks = Vec::with_capacity(data.len() / 8);
                    for chunk in data.as_chunks::<8>().0 {
                        let min = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                        let max = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                        peaks.push([min, max]);
                    }
                    let peaks = Arc::new(peaks);
                    if let Ok(mut cache) = self.memory_cache.lock() {
                        cache.insert(path_str, Arc::clone(&peaks));
                    }
                    return Some(peaks);
                }
            }
        }

        // 3. Dispatch to background worker to prevent UI thread blockage
        let mut set = match self.in_flight.lock() {
            Ok(s) => s,
            Err(_) => return None,
        };
        if !set.contains(&path_str) {
            set.insert(path_str);
            let _ = self.req_tx.send(path.to_path_buf());
        }

        None
    }

    /// Synchronous extraction fallback for headless export or tests.
    pub fn generate_sync<P: AsRef<Path>>(&self, file_path: P) -> Option<Arc<Vec<[f32; 2]>>> {
        let path = file_path.as_ref();
        let cache_path = self.get_cache_path(path);
        let peaks =
            extract_and_cache_waveform(&self.cache_dir, &cache_path, path, self.points_per_second)?;
        let peaks = Arc::new(peaks);
        if let Ok(mut mc) = self.memory_cache.lock() {
            mc.insert(path.to_string_lossy().to_string(), Arc::clone(&peaks));
        }
        Some(peaks)
    }
}

fn get_cache_path_static(cache_dir: &Path, file_path: &Path, points_per_second: u32) -> PathBuf {
    let meta = file_path.metadata().ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let key = format!("{:?}_{}_{}_{}", file_path, size, mtime, points_per_second);
    let hash = format!("{:x}", md5_hash(&key));
    cache_dir.join(format!("{}.dat", hash))
}

fn run_ffmpeg_waveform_decode(
    path_str: &str,
    sample_rate: u32,
    forced_input_codec: Option<&str>,
    stream_map: Option<&str>,
) -> Vec<u8> {
    let mut cmd = crate::ffmpeg::ffmpeg_cmd();
    cmd.args([
        "-v",
        "error",
        "-y",
        "-ignore_unknown",
        "-err_detect",
        "ignore_err",
    ]);
    cmd.args(["-protocol_whitelist", "file"]);
    if let Some(codec) = forced_input_codec {
        cmd.args(["-c:a", codec]);
    }
    cmd.args(["-i", path_str, "-vn", "-dn", "-sn"]);
    if let Some(map_spec) = stream_map {
        cmd.args(["-map", map_spec]);
    }
    cmd.args([
        "-ac",
        "1",
        "-ar",
        &sample_rate.to_string(),
        "-f",
        "s16le",
        "-",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    const MAX_WAVEFORM_PCM_BYTES: u64 = 128 * 1024 * 1024;
    let mut raw_pcm = Vec::new();
    if let Ok(mut guard) = crate::ffmpeg::ChildGuard::spawn(&mut cmd) {
        if let Some(stdout) = guard.take_stdout() {
            let _ = stdout
                .take(MAX_WAVEFORM_PCM_BYTES)
                .read_to_end(&mut raw_pcm);
        }
        let _ = guard.kill();
        let _ = guard.wait();
    }
    raw_pcm
}

fn extract_and_cache_waveform(
    cache_dir: &Path,
    cache_path: &Path,
    path: &Path,
    points_per_second: u32,
) -> Option<Vec<[f32; 2]>> {
    let path_str = path.to_str().unwrap_or("");
    if path_str.is_empty() {
        return None;
    }

    if let Ok(Some(peaks)) =
        crate::prism_backend::extract_waveform_peaks_prism(path, points_per_second)
    {
        if !peaks.is_empty() {
            let _ = fs::create_dir_all(cache_dir);
            let mut out_bytes = Vec::with_capacity(peaks.len() * 8);
            for &[min, max] in &peaks {
                out_bytes.extend_from_slice(&min.to_le_bytes());
                out_bytes.extend_from_slice(&max.to_le_bytes());
            }
            let _ = fs::write(cache_path, out_bytes);
            return Some(peaks);
        }
    }

    let sample_rate = points_per_second * 40;
    let detected_pcm = crate::analyzer::detect_forced_pcm_input_codec(path);

    let mut raw_pcm = Vec::new();

    if raw_pcm.len() < 80 {
        raw_pcm = if let Some(info) = detected_pcm {
            let b =
                run_ffmpeg_waveform_decode(path_str, sample_rate, Some(info.codec), Some("0:a:0?"));
            if b.len() >= 80 {
                b
            } else {
                run_ffmpeg_waveform_decode(path_str, sample_rate, None, Some("0:a:0?"))
            }
        } else {
            run_ffmpeg_waveform_decode(path_str, sample_rate, None, Some("0:a:0?"))
        };
    }

    if raw_pcm.len() < 80 {
        raw_pcm = run_ffmpeg_waveform_decode(path_str, sample_rate, None, None);
    }

    if raw_pcm.len() < 80 {
        for &codec in &[
            "pcm_s16be",
            "pcm_s24be",
            "pcm_s16le",
            "pcm_s24le",
            "pcm_s32be",
            "pcm_f32be",
        ] {
            raw_pcm =
                run_ffmpeg_waveform_decode(path_str, sample_rate, Some(codec), Some("0:a:0?"));
            if raw_pcm.len() < 80 {
                raw_pcm = run_ffmpeg_waveform_decode(path_str, sample_rate, Some(codec), None);
            }
            if raw_pcm.len() >= 80 {
                break;
            }
        }
    }

    if raw_pcm.len() < 80 {
        return None;
    }

    let num_samples = raw_pcm.len() / 2;
    let mut samples = Vec::with_capacity(num_samples);
    for chunk in raw_pcm.as_chunks::<2>().0 {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }

    let buckets = samples.len() / 40;
    let mut peaks: Vec<[f32; 2]> = Vec::with_capacity(buckets);
    for chunk in samples[..buckets * 40].as_chunks::<40>().0 {
        let mut min_val = i16::MAX;
        let mut max_val = i16::MIN;
        for &s in chunk {
            if s < min_val {
                min_val = s;
            }
            if s > max_val {
                max_val = s;
            }
        }
        peaks.push([min_val as f32 / 32768.0, max_val as f32 / 32768.0]);
    }

    let _ = fs::create_dir_all(cache_dir);
    let mut out_bytes = Vec::with_capacity(peaks.len() * 8);
    for &[min, max] in &peaks {
        out_bytes.extend_from_slice(&min.to_le_bytes());
        out_bytes.extend_from_slice(&max.to_le_bytes());
    }
    let _ = fs::write(cache_path, out_bytes);

    Some(peaks)
}

fn md5_hash(s: &str) -> u128 {
    let h1 = trim_core::paths::stable_hash_64(s.as_bytes());
    let rev: String = s.chars().rev().collect();
    let h2 = trim_core::paths::stable_hash_64(rev.as_bytes());
    ((h1 as u128) << 64) | (h2 as u128)
}

/// Computes the time offset (in seconds) to add to `ref_clip.timeline_in` so that `target_peaks`
/// aligns with `ref_peaks` using normalized envelope cross-correlation.
pub fn compute_audio_sync_offset(
    ref_peaks: &[[f32; 2]],
    target_peaks: &[[f32; 2]],
    points_per_second: u32,
) -> Option<f64> {
    if ref_peaks.len() < 4 || target_peaks.len() < 4 || points_per_second == 0 {
        return None;
    }

    let to_env = |peaks: &[[f32; 2]]| -> Vec<f32> {
        let raw: Vec<f32> = peaks.iter().map(|p| (p[1] - p[0]).abs() * 0.5).collect();
        let mean = raw.iter().sum::<f32>() / (raw.len() as f32);
        raw.into_iter().map(|v| (v - mean).max(0.0)).collect()
    };

    let a = to_env(ref_peaks);
    let b = to_env(target_peaks);

    let energy_a: f32 = a.iter().map(|v| v * v).sum();
    let energy_b: f32 = b.iter().map(|v| v * v).sum();
    let denom = (energy_a * energy_b).sqrt();
    if denom < 1e-6 {
        return None;
    }

    let max_lag = (a.len().max(b.len()) as isize).min((points_per_second as isize) * 30);
    let mut best_lag: isize = 0;
    let mut best_score: f32 = f32::MIN;

    for lag in -max_lag..=max_lag {
        let i_start = 0isize.max(lag) as usize;
        let i_end = (a.len() as isize).min(b.len() as isize + lag) as usize;
        if i_end <= i_start || (i_end - i_start) < 4 {
            continue;
        }
        let mut dot = 0.0_f32;
        for (i, &va) in a.iter().enumerate().take(i_end).skip(i_start) {
            let j = (i as isize - lag) as usize;
            dot += va * b[j];
        }
        let score = dot / denom;
        if score > best_score {
            best_score = score;
            best_lag = lag;
        }
    }

    Some(best_lag as f64 / (points_per_second as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_waveform_nonexistent_file() {
        let gen = WaveformGenerator::default();
        let wf = gen.get_waveform("/nonexistent/audio.mp3");
        assert!(wf.is_none());
    }

    #[test]
    fn test_waveform_cache_path_generation() {
        let gen = WaveformGenerator::default();
        let path = Path::new("/path/to/media.mp4");
        let cache_p = gen.get_cache_path(path);
        assert!(cache_p.to_string_lossy().ends_with(".dat"));
    }

    #[test]
    fn test_waveform_bounded_worker_pool_lifecycle() {
        let temp_dir = std::env::temp_dir().join("trim_wf_pool_test");
        let gen = WaveformGenerator::new(temp_dir, 50);

        // Submitting multiple nonexistent paths must not panic or block workers
        for i in 0..10 {
            let p = format!("/nonexistent/file_{}.wav", i);
            assert!(gen.get_waveform(&p).is_none());
        }
    }

    #[test]
    fn test_compute_audio_sync_offset_impulse() {
        let pps = 100u32;
        let mut ref_wf = vec![[-0.01_f32, 0.01_f32]; 200];
        let mut tgt_wf = vec![[-0.01_f32, 0.01_f32]; 200];

        // Impulse at 0.80s (idx 80) in reference, and at 0.30s (idx 30) in target
        ref_wf[80] = [-0.9, 0.9];
        ref_wf[81] = [-0.7, 0.7];
        tgt_wf[30] = [-0.9, 0.9];
        tgt_wf[31] = [-0.7, 0.7];

        // Target needs to start +0.50s after reference start so idx 30 lands on idx 80
        let offset = compute_audio_sync_offset(&ref_wf, &tgt_wf, pps).unwrap();
        assert!((offset - 0.50).abs() < 1e-3);
    }
}
