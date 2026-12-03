# triM. Saf Rust Codec & Render Motoru (`trim-codec` / `prisM-Engine`) Yol Haritası

> [!NOTE]
> **Güncel Durum (`feat/prism-engine-integration`):** Harici **prisM-Engine** (`media-core`, `media-audio`, `media-video`, `media-codecs`, `media-engine`) crate'leri `crates/trim-media/src/prism_backend.rs` (Faz A/B/D strangler adaptörü: MP4/MOV/MKV/WebM probe & seek) ve `crates/trim-export/src/prism_export.rs` (Faz E düz MP4 export + crop, temperature/tint, saturation/gamma, speed) üzerinden aktif olarak entegre edilmiştir. Aşağıdaki yol haritası tam FFmpeg'siz geçişin kalan adımlarını belgeler.

Bu belge, `triM.` (`2026.11.3+`) uygulamasındaki harici `ffmpeg` / `ffprobe` CLI alt süreç bağımlılığını kademeli olarak kaldırıp yerine tamamen Rust tabanlı bir medya/codec altyapısı (`crates/trim-codec`) ve offscreen GPU export motoru kurma planını özetler.

---

## Temel Mimari İlke

1. **Modüler Soyutlama (`crates/trim-codec`):** Workspace'e `trim-core`'a bağlı yeni bir `trim-codec` crate'i eklenir. `trim-media` ve `trim-export` doğrudan `ffmpeg`/`ffprobe` alt süreçleri başlatmak yerine `MediaDemuxer`, `MediaMuxer`, `AudioDecoder`, `AudioEncoder`, `VideoDecoder` ve `VideoEncoder` trait'lerini kullanır.
2. **Test Oracle Stratejisi:** Her saf Rust demuxer/decoder/encoder, testlerde sistem `ffmpeg`/`ffprobe` çıktısıyla kare-kare ve örnek-örnek (`bit-exact` veya yüksek `PSNR`/`SNR` eşiğiyle) karşılaştırılarak doğrulanır.
3. **Sıfır Kesinti Geçişi:** Geçiş boyunca eski `ffmpeg` CLI yolu opsiyonel fallback olarak korunur ve her faz tamamlandıkça ilgili katmanda devreden çıkarılır.

---

## Faz A — Saf Rust Konteyner & Demux/Mux (`ffprobe` İptali)

- **Kapsam:**
  - Saf Rust ISO-BMFF (MP4 / MOV) kutu okuyucu ve yazıcı (`ftyp`, `moov`, `trak`, `mdhd`, `stsd`, `stts`, `stsz`, `stco`/`co64`, `stss` keyframe indeksi).
  - Sony XAVC `ipcm` / `lpcm` / `twos` / `in24` gibi özel PCM atomlarının doğrudan Rust ile tespiti.
  - İkinci adımda Matroska / WebM (`EBML`) okuyucu.
- **Entegrasyon:** `crates/trim-media/src/analyzer.rs` içindeki `FFprobeAnalyzer`, harici süreç başlatmadan (`< 1 ms`) doğrudan `trim-codec` üzerinden çalışır.
- **Bitiş Kriteri (DoD):** `ffprobe` oracle testlerinde süre, çözünürlük, FPS, ses kanal sayısı/örnekleme hızı ve keyframe tablosu %100 eşleşir.

---

## Faz B — Saf Rust Ses Decode/Encode (`AudioMixer` FFmpeg İptali)

- **Kapsam:**
  - PCM/WAV, AAC, Opus, FLAC, MP3, Vorbis decode ve WAV/AAC/Opus encode.
  - Pencereli ses akışı (`10 sn` chunk) için doğrudan byte-offset seek desteği (`stss`/`stco` üzerinden).
- **Entegrasyon:** `crates/trim-media/src/audio/mixer.rs` içindeki `decode_audio_to_pcm` ve `decode_audio_chunk_to_pcm` fonksiyonları sıfır alt süreç (`ChildGuard` olmadan) çalışır.
- **Bitiş Kriteri (DoD):** `ffmpeg -f s16le` oracle çıktısıyla örnek farkı tolerans (`<= 1 LSB` / `SNR > 90 dB`) içinde kalır.

---

## Faz C — `trim-render` Offscreen GPU Export (`-filter_complex` İptali)

- **Kapsam:**
  - `crates/trim-render` içindeki `GpuCompositor` (veya `wgpu` tabanlı offscreen backend) penceresiz/headless ortamda kare üretecek hale getirilir.
  - `crates/trim-export/src/filtergraph/` metin üretimi yerine: zaman çizgisi kareleri `trim-render`'dan, ses tamponları `AudioMixer`'dan alınır ve doğrudan encoder + muxer'a beslenir.
- **Kazanç:** Önizleme ile dışa aktarım **%100 piksel-birebir eşit** olur; `filter_complex` sözdizimi/uyumsuzluk sınıfı tamamen ortadan kalkar.

---

## Faz D — Saf Rust Video Decoder'lar (Kolaydan Zora)

1. **D.1 Intra-Frame Codec'ler (`ProRes 422/4444`, `MJPEG`):**
   - Yalnızca kare içi DCT + VLC/entropy coding içerdiği için saf Rust'ta en hızlı geliştirilen ve `triM.` proxy/ara formatı olarak hemen kullanılabilen katmandır.
2. **D.2 Saf Rust `H.264 (AVC)` Decoder:**
   - NALU / SPS / PPS ayrıştırma, CAVLC + CABAC entropy decode, Intra/Inter (`P`/`B` kare) hareket telafisi, in-loop deblocking filtresi.
   - `HotDecoderPool` ile bellek içi frame-accurate seek (`< 5 ms`, sıfır process spawn).
3. **D.3 `AV1` / `HEVC (H.265)` / `VP9` Decoder'lar.**
- **Bitiş Kriteri (DoD):** Her codec için `ffmpeg` referans kareleriyle `bit-exact` (veya IDCT yuvarlama farkı olan formatlarda `PSNR >= 60 dB`) oracle testleri yeşil geçer.

---

## Faz E — Saf Rust Video Encoder'lar & OS Donanım Hızlandırma

- **E.1 Saf Rust Encoder'lar:** `ProRes` encoder, ardından `H.264` (Baseline/Main) + `AV1` encoder'ları ve Faz A'daki MP4 muxer ile birleştirme — bu noktada `triM.` **sıfır harici araçla** açar, kurgular ve `.mp4`/`.mov` dışa aktarır.
- **E.2 OS Native Donanım Katmanı (4K 60fps Hız İçin):**
  - **Linux:** `VA-API` / `Vulkan Video`
  - **Windows:** `Media Foundation`
  - **macOS:** `VideoToolbox`
- **E.3 Kapanış:** `ffmpeg` CLI bağımlılığı varsayılan olarak kaldırılır (yalnızca isteğe bağlı `legacy-ffmpeg` feature flag'i kalabilir).
