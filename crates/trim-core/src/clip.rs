//! Clip model for timeline items.

use crate::keyframe::{interpolate_keyframes, Interpolation, Keyframe};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioEqPreset {
    #[default]
    Flat,
    VoiceClarity,
    BassBoost,
    Podcast,
    DenoiseGate,
}

impl AudioEqPreset {
    pub const ALL: &'static [Self] = &[
        Self::Flat,
        Self::VoiceClarity,
        Self::BassBoost,
        Self::Podcast,
        Self::DenoiseGate,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Flat => "Düz (Doğal)",
            Self::VoiceClarity => "Konuşma / Vokal Netliği",
            Self::BassBoost => "Derin Bas (Bass Boost)",
            Self::Podcast => "Podcast Yayını",
            Self::DenoiseGate => "Dip Ses / Gürültü Filtresi",
        }
    }
}

pub use crate::color::{
    BrightnessContrastPreset, CameraLogProfile, ColorGradeParams, CustomCurvesConfig,
    FilmStockFormat, HslCurvesConfig, HslQualifierConfig, LookCategory, LutPreset,
    WhiteBalancePreset,
};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ParametricEqBand {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub freq_hz: f32,
    #[serde(default)]
    pub gain_db: f32,
    #[serde(default = "default_one_f32")]
    pub q: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParametricEqConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_eq_bands")]
    pub bands: [ParametricEqBand; 6],
}

fn default_eq_bands() -> [ParametricEqBand; 6] {
    [
        ParametricEqBand {
            enabled: true,
            freq_hz: 80.0,
            gain_db: 0.0,
            q: 0.71,
        },
        ParametricEqBand {
            enabled: true,
            freq_hz: 200.0,
            gain_db: 0.0,
            q: 1.0,
        },
        ParametricEqBand {
            enabled: true,
            freq_hz: 650.0,
            gain_db: 0.0,
            q: 1.2,
        },
        ParametricEqBand {
            enabled: true,
            freq_hz: 2000.0,
            gain_db: 0.0,
            q: 1.2,
        },
        ParametricEqBand {
            enabled: true,
            freq_hz: 5500.0,
            gain_db: 0.0,
            q: 1.0,
        },
        ParametricEqBand {
            enabled: true,
            freq_hz: 12000.0,
            gain_db: 0.0,
            q: 0.71,
        },
    ]
}

impl Default for ParametricEqConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bands: default_eq_bands(),
        }
    }
}

impl ParametricEqConfig {
    pub fn is_flat(&self) -> bool {
        !self.enabled
            || self
                .bands
                .iter()
                .all(|b| !b.enabled || b.gain_db.abs() < 0.05)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioCompressorConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Threshold in dB (`-48.0..=0.0`, default `-18.0`).
    #[serde(default = "default_comp_threshold")]
    pub threshold_db: f32,
    /// Compression ratio (`1.0..=20.0`, default `3.0`).
    #[serde(default = "default_comp_ratio")]
    pub ratio: f32,
    /// Attack time in ms (`1.0..=200.0`, default `15.0`).
    #[serde(default = "default_comp_attack")]
    pub attack_ms: f32,
    /// Release time in ms (`10.0..=1000.0`, default `150.0`).
    #[serde(default = "default_comp_release")]
    pub release_ms: f32,
    /// Makeup gain in dB (`0.0..=24.0`, default `2.0`).
    #[serde(default = "default_comp_makeup")]
    pub makeup_db: f32,
    /// Brickwall limiter at `-1.0 dBTP`.
    #[serde(default = "default_true")]
    pub limiter_enabled: bool,
    /// De-Esser sibilance reduction (`0.0..=1.0`, default `0.0`).
    #[serde(default)]
    pub de_esser: f32,
}

fn default_comp_threshold() -> f32 {
    -18.0
}
fn default_comp_ratio() -> f32 {
    3.0
}
fn default_comp_attack() -> f32 {
    15.0
}
fn default_comp_release() -> f32 {
    150.0
}
fn default_comp_makeup() -> f32 {
    2.0
}

impl Default for AudioCompressorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_db: default_comp_threshold(),
            ratio: default_comp_ratio(),
            attack_ms: default_comp_attack(),
            release_ms: default_comp_release(),
            makeup_db: default_comp_makeup(),
            limiter_enabled: true,
            de_esser: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CornerPinConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_cp_tl")]
    pub top_left: [f32; 2],
    #[serde(default = "default_cp_tr")]
    pub top_right: [f32; 2],
    #[serde(default = "default_cp_br")]
    pub bottom_right: [f32; 2],
    #[serde(default = "default_cp_bl")]
    pub bottom_left: [f32; 2],
}

fn default_cp_tl() -> [f32; 2] {
    [0.0, 0.0]
}
fn default_cp_tr() -> [f32; 2] {
    [1.0, 0.0]
}
fn default_cp_br() -> [f32; 2] {
    [1.0, 1.0]
}
fn default_cp_bl() -> [f32; 2] {
    [0.0, 1.0]
}

impl Default for CornerPinConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            top_left: [0.0, 0.0],
            top_right: [1.0, 0.0],
            bottom_right: [1.0, 1.0],
            bottom_left: [0.0, 1.0],
        }
    }
}

impl CornerPinConfig {
    pub fn is_active(&self) -> bool {
        self.enabled
            && ((self.top_left[0] - 0.0).abs() > 1e-3
                || (self.top_left[1] - 0.0).abs() > 1e-3
                || (self.top_right[0] - 1.0).abs() > 1e-3
                || (self.top_right[1] - 0.0).abs() > 1e-3
                || (self.bottom_right[0] - 1.0).abs() > 1e-3
                || (self.bottom_right[1] - 1.0).abs() > 1e-3
                || (self.bottom_left[0] - 0.0).abs() > 1e-3
                || (self.bottom_left[1] - 1.0).abs() > 1e-3)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionStyle {
    #[default]
    Standard,
    PopUpBouncy,
    WordHighlightYellow,
    WordHighlightNeon,
    BoxBackground,
}

impl CaptionStyle {
    pub const ALL: &'static [Self] = &[
        Self::Standard,
        Self::PopUpBouncy,
        Self::WordHighlightYellow,
        Self::WordHighlightNeon,
        Self::BoxBackground,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Standard => "Klasik Standart Altyazı",
            Self::PopUpBouncy => "◈ Pop-Up / Zıplayan Kelime (TikTok / Reels)",
            Self::WordHighlightYellow => "▸ Sarı Vurgulu Kelime (YouTube Shorts)",
            Self::WordHighlightNeon => "● Neon Yeşil Vurgu (Dinamik)",
            Self::BoxBackground => "■ Arka Plan Kutulu (Modern NLE)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionTitleStyle {
    #[default]
    None,
    Typewriter,
    LowerThird,
    CinematicZoom,
    Ticker,
    BoxReveal,
    RollingCredits,
    ChapterCard,
}

impl MotionTitleStyle {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Typewriter,
        Self::LowerThird,
        Self::CinematicZoom,
        Self::Ticker,
        Self::BoxReveal,
        Self::RollingCredits,
        Self::ChapterCard,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::None => "Statik Metin",
            Self::Typewriter => "▸ Daktilo (Harf Harf)",
            Self::LowerThird => "◧ Alt Bant (Lower Third)",
            Self::CinematicZoom => "◈ Sinematik Büyüme (Fade & Zoom)",
            Self::Ticker => "≡ Kayan Yazı (Haber Şeridi)",
            Self::BoxReveal => "■ Kutulu Açılış (Box Reveal)",
            Self::RollingCredits => "↑ Sinema Akan Jenerik (Rolling Credits)",
            Self::ChapterCard => "⊞ Perde / Bölüm Kartı (Chapter Card)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorLabel {
    #[default]
    None,
    Blue,
    Green,
    Orange,
    Purple,
    Yellow,
    Red,
    Cyan,
    Magenta,
}

impl ColorLabel {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Blue,
        Self::Green,
        Self::Orange,
        Self::Purple,
        Self::Yellow,
        Self::Red,
        Self::Cyan,
        Self::Magenta,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::None => "Varsayılan (Gri/Kanal Rengi)",
            Self::Blue => "Mavi (B-Roll / Sahne)",
            Self::Green => "Yeşil (Röportaj / A-Roll)",
            Self::Orange => "Turuncu (Aksiyon / Vurgu)",
            Self::Purple => "Mor (Müzik / SFX)",
            Self::Yellow => "Sarı (Diyalog / Vokal)",
            Self::Red => "Kırmızı (Önemli / Düzeltme)",
            Self::Cyan => "Camgöbeği (VFX / Grafik)",
            Self::Magenta => "Pembe / Magenta (Sosyal Medya)",
        }
    }

    pub fn color_rgb(&self) -> Option<[u8; 3]> {
        match self {
            Self::None => None,
            Self::Blue => Some([59, 130, 246]),
            Self::Green => Some([34, 197, 94]),
            Self::Orange => Some([249, 115, 22]),
            Self::Purple => Some([168, 85, 247]),
            Self::Yellow => Some([234, 179, 8]),
            Self::Red => Some([239, 68, 68]),
            Self::Cyan => Some([6, 182, 212]),
            Self::Magenta => Some([236, 72, 153]),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanZoomPreset {
    #[default]
    None,
    ZoomIn,
    ZoomOut,
    PanLeft,
    PanRight,
    DramaticZoom,
}

impl PanZoomPreset {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::PanLeft,
        Self::PanRight,
        Self::DramaticZoom,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::None => "Yok (Sabit)",
            Self::ZoomIn => "↗ Yavaşça Yaklaş (Zoom In)",
            Self::ZoomOut => "↙ Yavaşça Uzaklaş (Zoom Out)",
            Self::PanLeft => "← Sola Kay (Pan Left)",
            Self::PanRight => "→ Sağa Kay (Pan Right)",
            Self::DramaticZoom => "◈ Hızlı Dramatik Yaklaş",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChromaKeyConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_chromakey_green")]
    pub key_color: [u8; 3],
    #[serde(default = "default_chromakey_similarity")]
    pub similarity: f32,
    #[serde(default = "default_chromakey_smoothness")]
    pub smoothness: f32,
}

fn default_chromakey_green() -> [u8; 3] {
    [0, 255, 0]
}
fn default_chromakey_similarity() -> f32 {
    0.25
}
fn default_chromakey_smoothness() -> f32 {
    0.10
}

impl Default for ChromaKeyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            key_color: default_chromakey_green(),
            similarity: default_chromakey_similarity(),
            smoothness: default_chromakey_smoothness(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColorWheelsConfig {
    #[serde(default = "default_zero_vec3")]
    pub lift: [f32; 3], // RGB shift for Shadows: [-0.5 .. 0.5]
    #[serde(default = "default_one_vec3")]
    pub gamma: [f32; 3], // RGB shift for Midtones: [0.2 .. 2.0]
    #[serde(default = "default_one_vec3")]
    pub gain: [f32; 3], // RGB multiplier for Highlights: [0.0 .. 2.0]
    #[serde(default = "default_zero_vec3")]
    pub luminance: [f32; 3], // Lift, Gamma, Gain Y/brightness sliders
}

fn default_zero_vec3() -> [f32; 3] {
    [0.0, 0.0]
        .into_iter()
        .chain([0.0])
        .collect::<Vec<_>>()
        .try_into()
        .unwrap_or([0.0, 0.0, 0.0])
}
fn default_one_vec3() -> [f32; 3] {
    [1.0, 1.0, 1.0]
}

impl Default for ColorWheelsConfig {
    fn default() -> Self {
        Self {
            lift: [0.0, 0.0, 0.0],
            gamma: default_one_vec3(),
            gain: default_one_vec3(),
            luminance: [0.0, 0.0, 0.0],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualizerStyle {
    #[default]
    WaveformBars,
    SpectrumLine,
    CircularPulsing,
}

impl VisualizerStyle {
    pub const ALL: &'static [Self] = &[
        Self::WaveformBars,
        Self::SpectrumLine,
        Self::CircularPulsing,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Self::WaveformBars => "📊 Dalga Boyu Çubukları (Bars)",
            Self::SpectrumLine => "📈 Frekans Spektrumu Çizgisi (Spectrum)",
            Self::CircularPulsing => "🟣 Dairesel / Nabız Görselleştirici",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioVisualizerConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub style: VisualizerStyle,
    #[serde(default = "default_visualizer_color")]
    pub color: [u8; 4],
    #[serde(default = "default_visualizer_pos_y")]
    pub pos_y: f32,
    #[serde(default = "default_one_f32")]
    pub scale: f32,
}

fn default_visualizer_color() -> [u8; 4] {
    [99, 102, 241, 255]
}
fn default_visualizer_pos_y() -> f32 {
    0.75
}
fn default_one_f32() -> f32 {
    1.0
}

impl Default for AudioVisualizerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            style: VisualizerStyle::WaveformBars,
            color: default_visualizer_color(),
            pos_y: default_visualizer_pos_y(),
            scale: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextOverlay {
    pub content: String,
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    #[serde(default = "default_white_color")]
    pub text_color: [u8; 4],
    #[serde(default)]
    pub bg_color: Option<[u8; 4]>,
    #[serde(default = "default_half_f32")]
    pub pos_x: f32,
    #[serde(default = "default_subtitle_pos_y")]
    pub pos_y: f32,
    #[serde(default = "default_true")]
    pub has_shadow: bool,
    #[serde(default)]
    pub caption_style: CaptionStyle,
    #[serde(default = "default_highlight_color")]
    pub highlight_color: [u8; 4],
    #[serde(default)]
    pub motion_style: MotionTitleStyle,
    #[serde(default)]
    pub subtitle_text: Option<String>,
    #[serde(default = "default_font_family")]
    pub font_family: String,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub stroke_width: f32,
    #[serde(default = "default_black_color")]
    pub stroke_color: [u8; 4],
    #[serde(default)]
    pub letter_spacing: f32,
    #[serde(default = "default_shadow_dist")]
    pub shadow_distance: f32,
}

/// Curated list of widely used video-editing, web, and system font families.
pub const POPULAR_FONT_FAMILIES: &[&str] = &[
    "Sans-Serif",
    "Serif",
    "Monospace",
    "Arial",
    "Helvetica",
    "Times New Roman",
    "Georgia",
    "Verdana",
    "Tahoma",
    "Trebuchet MS",
    "Courier New",
    "Impact",
    "Montserrat",
    "Bebas Neue",
    "Oswald",
    "Anton",
    "Poppins",
    "Roboto",
    "Open Sans",
    "Lato",
    "Inter",
    "Raleway",
    "Playfair Display",
    "Cinzel",
    "Lobster",
    "Pacifico",
    "DejaVu Sans",
    "DejaVu Serif",
    "Liberation Sans",
    "Noto Sans",
    "Ubuntu",
];

fn default_font_family() -> String {
    "Sans-Serif".to_string()
}

fn default_font_size() -> f32 {
    42.0
}
fn default_white_color() -> [u8; 4] {
    [255, 255, 255, 255]
}
fn default_black_color() -> [u8; 4] {
    [0, 0, 0, 255]
}
fn default_shadow_dist() -> f32 {
    3.0
}
fn default_highlight_color() -> [u8; 4] {
    [255, 230, 0, 255] // Yellow pop
}
fn default_half_f32() -> f32 {
    0.5
}
fn default_subtitle_pos_y() -> f32 {
    0.82
}
fn default_true() -> bool {
    true
}

impl Default for TextOverlay {
    fn default() -> Self {
        Self {
            content: "Yeni Başlık".to_string(),
            font_size: 42.0,
            text_color: [255, 255, 255, 255],
            bg_color: None,
            pos_x: 0.5,
            pos_y: 0.82,
            has_shadow: true,
            caption_style: CaptionStyle::Standard,
            highlight_color: default_highlight_color(),
            motion_style: MotionTitleStyle::None,
            subtitle_text: None,
            font_family: default_font_family(),
            bold: false,
            italic: false,
            stroke_width: 0.0,
            stroke_color: default_black_color(),
            letter_spacing: 0.0,
            shadow_distance: default_shadow_dist(),
        }
    }
}

impl TextOverlay {
    /// Converts Turkish characters (`Ğ, ğ, Ş, ş, İ, ı, Ç, ç, Ö, ö, Ü, ü`) to their ASCII
    /// display-font equivalents (`G, g, S, s, I, i, C, c, O, o, U, u`).
    pub fn convert_turkish_to_ascii(input: &str) -> String {
        input
            .chars()
            .map(|c| match c {
                'Ğ' => 'G',
                'ğ' => 'g',
                'Ş' => 'S',
                'ş' => 's',
                'İ' => 'I',
                'ı' => 'i',
                'Ç' => 'C',
                'ç' => 'c',
                'Ö' => 'O',
                'ö' => 'o',
                'Ü' => 'U',
                'ü' => 'u',
                other => other,
            })
            .collect()
    }

    /// Returns true if `font_family` points to a custom `.ttf` / `.otf` font file path.
    pub fn is_custom_font_file(&self) -> bool {
        let lower = self.font_family.trim().to_lowercase();
        lower.ends_with(".ttf") || lower.ends_with(".otf")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: String,
    pub media_id: String,
    #[serde(default)]
    pub name: String,
    pub timeline_in: f64,
    pub timeline_out: f64,
    #[serde(default)]
    pub source_in: f64,
    #[serde(default)]
    pub source_out: Option<f64>,
    #[serde(default = "default_speed")]
    pub speed: f64,
    #[serde(default)]
    pub reverse: bool,
    #[serde(default)]
    pub fade_in: f64,
    #[serde(default)]
    pub fade_out: f64,
    #[serde(default)]
    pub transition_in: Option<String>,
    #[serde(default)]
    pub transition_out: Option<String>,
    #[serde(default)]
    pub brightness: f64,
    #[serde(default = "default_one")]
    pub contrast: f64,
    #[serde(default = "default_one")]
    pub saturation: f64,
    #[serde(default = "default_one")]
    pub gamma: f64,
    #[serde(default)]
    pub temperature: f64,
    #[serde(default)]
    pub tint: f64,
    #[serde(default)]
    pub wb_preset: WhiteBalancePreset,
    #[serde(default)]
    pub bc_preset: BrightnessContrastPreset,
    #[serde(default)]
    pub lut_preset: LutPreset,
    #[serde(default)]
    pub custom_lut_path: Option<String>,
    #[serde(default = "default_one")]
    pub volume: f64,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub eq_preset: AudioEqPreset,
    #[serde(default)]
    pub noise_gate: bool,
    #[serde(default)]
    pub text_overlay: Option<TextOverlay>,
    #[serde(default)]
    pub pos_x: f64,
    #[serde(default)]
    pub pos_y: f64,
    #[serde(default = "default_one")]
    pub scale: f64,
    #[serde(default)]
    pub rotation: f64,
    #[serde(default = "default_one")]
    pub opacity: f64,
    #[serde(default)]
    pub keyframes: HashMap<String, Vec<Keyframe>>,
    #[serde(default)]
    pub linked_group_id: Option<String>,
    #[serde(default)]
    pub chromakey: Option<ChromaKeyConfig>,
    #[serde(default)]
    pub color_wheels: Option<ColorWheelsConfig>,
    #[serde(default)]
    pub audio_visualizer: Option<AudioVisualizerConfig>,
    #[serde(default)]
    pub color_label: ColorLabel,
    #[serde(default)]
    pub crop_left: f32,
    #[serde(default)]
    pub crop_right: f32,
    #[serde(default)]
    pub crop_top: f32,
    #[serde(default)]
    pub crop_bottom: f32,
    #[serde(default)]
    pub nested_sequence_id: Option<String>,
    #[serde(default)]
    pub blend_mode: crate::compositing::BlendMode,
    #[serde(default)]
    pub clip_kind: crate::compositing::ClipKind,
    #[serde(default)]
    pub masks: Vec<crate::mask::Mask>,
    #[serde(default)]
    pub blur: f32,
    #[serde(default)]
    pub sharpen: f32,
    #[serde(default)]
    pub vignette: f32,
    #[serde(default)]
    pub film_grain: f32,
    #[serde(default)]
    pub stabilization_strength: f32,
    #[serde(default)]
    pub voice_denoise: f32,
    #[serde(default)]
    pub custom_curves: Option<CustomCurvesConfig>,
    #[serde(default)]
    pub hsl_curves: Option<HslCurvesConfig>,
    #[serde(default)]
    pub hsl_qualifier: Option<HslQualifierConfig>,
    #[serde(default)]
    pub halation: f32,
    #[serde(default)]
    pub bloom: f32,
    #[serde(default)]
    pub chromatic_aberration: f32,
    #[serde(default)]
    pub glitch_amount: f32,
    #[serde(default)]
    pub vhs_amount: f32,
    #[serde(default)]
    pub lens_distortion: f32,
    #[serde(default)]
    pub motion_blur_amount: f32,
    #[serde(default)]
    pub parametric_eq: Option<ParametricEqConfig>,
    #[serde(default)]
    pub compressor: Option<AudioCompressorConfig>,
    #[serde(default)]
    pub pan: f64,
    #[serde(default = "default_true")]
    pub pitch_lock: bool,
    #[serde(default)]
    pub reverb_amount: f32,
    #[serde(default)]
    pub echo_amount: f32,
    #[serde(default)]
    pub corner_pin: Option<CornerPinConfig>,
    #[serde(default)]
    pub track_matte_above: bool,
    #[serde(default)]
    pub camera_log_profile: CameraLogProfile,
    #[serde(default)]
    pub film_format: FilmStockFormat,
    #[serde(default)]
    pub highlight_rolloff: f32,
    #[serde(default)]
    pub diffusion: f32,
    #[serde(default)]
    pub mist: f32,
    #[serde(default)]
    pub gate_weave: f32,
}

fn default_speed() -> f64 {
    1.0
}
fn default_one() -> f64 {
    1.0
}

impl Default for Clip {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            media_id: String::new(),
            name: String::new(),
            timeline_in: 0.0,
            timeline_out: 5.0,
            source_in: 0.0,
            source_out: None,
            speed: 1.0,
            reverse: false,
            fade_in: 0.0,
            fade_out: 0.0,
            transition_in: None,
            transition_out: None,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            temperature: 0.0,
            tint: 0.0,
            wb_preset: WhiteBalancePreset::Custom,
            bc_preset: BrightnessContrastPreset::Neutral,
            lut_preset: LutPreset::None,
            custom_lut_path: None,
            volume: 1.0,
            muted: false,
            eq_preset: AudioEqPreset::default(),
            noise_gate: false,
            text_overlay: None,
            pos_x: 0.0,
            pos_y: 0.0,
            scale: 1.0,
            rotation: 0.0,
            opacity: 1.0,
            keyframes: HashMap::new(),
            linked_group_id: None,
            chromakey: None,
            color_wheels: None,
            audio_visualizer: None,
            color_label: ColorLabel::None,
            crop_left: 0.0,
            crop_right: 0.0,
            crop_top: 0.0,
            crop_bottom: 0.0,
            nested_sequence_id: None,
            blend_mode: crate::compositing::BlendMode::default(),
            clip_kind: crate::compositing::ClipKind::default(),
            masks: Vec::new(),
            blur: 0.0,
            sharpen: 0.0,
            vignette: 0.0,
            film_grain: 0.0,
            stabilization_strength: 0.0,
            voice_denoise: 0.0,
            custom_curves: None,
            hsl_curves: None,
            hsl_qualifier: None,
            halation: 0.0,
            bloom: 0.0,
            chromatic_aberration: 0.0,
            glitch_amount: 0.0,
            vhs_amount: 0.0,
            lens_distortion: 0.0,
            motion_blur_amount: 0.0,
            parametric_eq: None,
            compressor: None,
            pan: 0.0,
            pitch_lock: true,
            reverb_amount: 0.0,
            echo_amount: 0.0,
            corner_pin: None,
            track_matte_above: false,
            camera_log_profile: CameraLogProfile::Rec709,
            film_format: FilmStockFormat::None,
            highlight_rolloff: 0.0,
            diffusion: 0.0,
            mist: 0.0,
            gate_weave: 0.0,
        }
    }
}

impl Clip {
    /// Returns true if this clip is an adjustment layer (media-less compositing layer).
    pub fn is_adjustment_layer(&self) -> bool {
        matches!(
            self.clip_kind,
            crate::compositing::ClipKind::AdjustmentLayer
        )
    }

    /// Creates a new adjustment layer clip spanning `[timeline_in, timeline_out)`.
    pub fn new_adjustment_layer(timeline_in: f64, timeline_out: f64) -> Self {
        let safe_in = if timeline_in.is_finite() {
            timeline_in.max(0.0)
        } else {
            0.0
        };
        let safe_out = if timeline_out.is_finite() {
            timeline_out.max(safe_in + 0.04)
        } else {
            safe_in + 0.04
        };
        let duration = safe_out - safe_in;
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: "Ayar Katmanı".to_string(),
            media_id: String::new(),
            timeline_in: safe_in,
            timeline_out: safe_out,
            source_in: 0.0,
            source_out: Some(duration),
            clip_kind: crate::compositing::ClipKind::AdjustmentLayer,
            ..Self::default()
        }
    }
}

impl Clip {
    pub fn has_color_adjustments(&self) -> bool {
        self.camera_log_profile != CameraLogProfile::Rec709
            || self.film_format != FilmStockFormat::None
            || self.highlight_rolloff > 1e-4
            || self.diffusion > 1e-4
            || self.mist > 1e-4
            || self.gate_weave > 1e-4
            || self.brightness.abs() > 1e-4
            || (self.contrast - 1.0).abs() > 1e-4
            || (self.saturation - 1.0).abs() > 1e-4
            || (self.gamma - 1.0).abs() > 1e-4
            || self.temperature.abs() > 1e-4
            || self.tint.abs() > 1e-4
            || self.lut_preset != LutPreset::None
            || self.custom_lut_path.is_some()
            || self.color_wheels.is_some()
            || self
                .custom_curves
                .as_ref()
                .is_some_and(|c| !c.is_identity())
            || self.hsl_curves.as_ref().is_some_and(|c| !c.is_identity())
            || self.hsl_qualifier.as_ref().is_some_and(|q| q.enabled)
            || self.blur > 1e-4
            || self.sharpen > 1e-4
            || self.vignette > 1e-4
            || self.film_grain > 1e-4
            || self.halation > 1e-4
            || self.bloom > 1e-4
            || self.chromatic_aberration > 1e-4
            || self.glitch_amount > 1e-4
            || self.vhs_amount > 1e-4
            || self.lens_distortion.abs() > 1e-4
            || self.motion_blur_amount > 1e-4
    }

    /// Returns true if the clip uses color pipeline stages (Camera Log profile, Film Stock Emulation,
    /// Highlight Roll-off, 6-Vector HSL Curves, or 3D HSL Qualifier) that require baking a 3D `.cube`
    /// LUT for exact FFmpeg export parity.
    pub fn needs_baked_cube_lut(&self) -> bool {
        self.camera_log_profile != CameraLogProfile::Rec709
            || self.film_format != FilmStockFormat::None
            || self.highlight_rolloff > 1e-4
            || self.hsl_curves.as_ref().is_some_and(|c| !c.is_identity())
            || self
                .hsl_qualifier
                .as_ref()
                .is_some_and(|q| q.enabled && !q.show_matte)
    }

    /// Evaluates the full per-pixel color pipeline for normalized `[0.0, 1.0]` RGB input,
    /// matching the OpenGL fragment shader and CPU preview grading pipeline.
    #[inline]
    pub fn evaluate_color_pipeline_rgb(&self, r: f32, g: f32, b: f32) -> [f32; 3] {
        // 0. Camera Log -> Rec.709 conversion
        let [mut r, mut g, mut b] = self.camera_log_profile.apply_rgb(r, g, b);

        // 1. 3-Point Color Wheels (Lift / Gamma / Gain + Luminance offsets)
        if let Some(cw) = &self.color_wheels {
            let luma = 0.299 * r + 0.587 * g + 0.114 * b;
            let shadow_w = (1.0 - luma * 2.0).clamp(0.0, 1.0);
            let hi_w = ((luma - 0.5) * 2.0).clamp(0.0, 1.0);
            let mid_w = (1.0 - shadow_w - hi_w).clamp(0.0, 1.0);

            let lift = [
                cw.lift[0] + cw.luminance[0],
                cw.lift[1] + cw.luminance[0],
                cw.lift[2] + cw.luminance[0],
            ];
            let gamma = [
                (cw.gamma[0] + cw.luminance[1]).max(0.05),
                (cw.gamma[1] + cw.luminance[1]).max(0.05),
                (cw.gamma[2] + cw.luminance[1]).max(0.05),
            ];
            let gain = [
                (cw.gain[0] + cw.luminance[2]).max(0.0),
                (cw.gain[1] + cw.luminance[2]).max(0.0),
                (cw.gain[2] + cw.luminance[2]).max(0.0),
            ];

            r += lift[0] * (128.0 / 255.0) * shadow_w;
            g += lift[1] * (128.0 / 255.0) * shadow_w;
            b += lift[2] * (128.0 / 255.0) * shadow_w;

            r *= 1.0 + (gamma[0] - 1.0) * mid_w;
            g *= 1.0 + (gamma[1] - 1.0) * mid_w;
            b *= 1.0 + (gamma[2] - 1.0) * mid_w;

            r *= 1.0 + (gain[0] - 1.0) * hi_w;
            g *= 1.0 + (gain[1] - 1.0) * hi_w;
            b *= 1.0 + (gain[2] - 1.0) * hi_w;

            r = r.clamp(0.0, 1.0);
            g = g.clamp(0.0, 1.0);
            b = b.clamp(0.0, 1.0);
        }

        // 2. White Balance, Contrast, Brightness, Gamma, Saturation, and Creative Look Preset
        let params = self.color_grade_params();
        [r, g, b] = crate::color::apply_color_grade_normalized(r, g, b, &params);

        // 3. Custom RGB / Luma Spline Curves
        if let Some(curves) = &self.custom_curves {
            if !curves.is_identity() {
                [r, g, b] = curves.apply_rgb(r, g, b);
            }
        }

        // 4. 6-Vector HSL Curves
        if let Some(hsl) = &self.hsl_curves {
            if !hsl.is_identity() {
                [r, g, b] = hsl.apply_rgb(r, g, b);
            }
        }

        // 5. 3D HSL Qualifier
        if let Some(qual) = &self.hsl_qualifier {
            if qual.enabled {
                [r, g, b] = qual.apply_rgb(r, g, b);
            }
        }

        // 6. Analog Film Stock Emulation (35mm / 16mm / 8mm) & Highlight Roll-off Knee
        if self.film_format != FilmStockFormat::None || self.highlight_rolloff > 1e-4 {
            [r, g, b] = self.film_format.apply_rgb(r, g, b, self.highlight_rolloff);
        }

        [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]
    }

    pub fn color_grade_params(&self) -> ColorGradeParams {
        ColorGradeParams {
            temperature: self.temperature as f32,
            tint: self.tint as f32,
            brightness: self.brightness as f32,
            contrast: self.contrast as f32,
            gamma: self.gamma as f32,
            saturation: self.saturation as f32,
            lut_preset: self.lut_preset,
        }
    }

    pub fn apply_wb_preset(&mut self, preset: WhiteBalancePreset) {
        self.wb_preset = preset;
        if let Some((temp, tint)) = preset.temperature_tint() {
            self.temperature = temp;
            self.tint = tint;
        }
    }

    pub fn apply_bc_preset(&mut self, preset: BrightnessContrastPreset) {
        self.bc_preset = preset;
        let (b, c, g) = preset.params();
        self.brightness = b;
        self.contrast = c;
        self.gamma = g;
    }

    pub fn reset_color_grading(&mut self) {
        self.camera_log_profile = CameraLogProfile::Rec709;
        self.film_format = FilmStockFormat::None;
        self.highlight_rolloff = 0.0;
        self.diffusion = 0.0;
        self.mist = 0.0;
        self.gate_weave = 0.0;
        self.brightness = 0.0;
        self.contrast = 1.0;
        self.saturation = 1.0;
        self.gamma = 1.0;
        self.temperature = 0.0;
        self.tint = 0.0;
        self.wb_preset = WhiteBalancePreset::Custom;
        self.bc_preset = BrightnessContrastPreset::Neutral;
        self.lut_preset = LutPreset::None;
        self.custom_lut_path = None;
        self.color_wheels = None;
        self.custom_curves = None;
        self.hsl_curves = None;
        self.hsl_qualifier = None;
        self.blur = 0.0;
        self.sharpen = 0.0;
        self.vignette = 0.0;
        self.film_grain = 0.0;
        self.halation = 0.0;
        self.bloom = 0.0;
        self.chromatic_aberration = 0.0;
        self.glitch_amount = 0.0;
        self.vhs_amount = 0.0;
        self.lens_distortion = 0.0;
        self.motion_blur_amount = 0.0;
    }
    pub fn is_nested_sequence(&self) -> bool {
        self.nested_sequence_id.is_some()
    }

    pub fn new_nested_sequence(
        sequence_id: impl Into<String>,
        name: impl Into<String>,
        in_pt: f64,
        out_pt: f64,
    ) -> Self {
        let seq_id = sequence_id.into();
        let mut cl = Self::new(format!("seq:{}", seq_id), in_pt, out_pt);
        cl.name = name.into();
        cl.nested_sequence_id = Some(seq_id);
        cl.color_label = ColorLabel::Purple;
        cl
    }

    pub fn has_crop(&self) -> bool {
        self.crop_left > 0.0
            || self.crop_right > 0.0
            || self.crop_top > 0.0
            || self.crop_bottom > 0.0
    }

    pub fn new(media_id: impl Into<String>, timeline_in: f64, timeline_out: f64) -> Self {
        let safe_in = if timeline_in.is_finite() {
            timeline_in.max(0.0)
        } else {
            0.0
        };
        let safe_out = if timeline_out.is_finite() {
            timeline_out
        } else {
            safe_in + 0.04
        };
        let dur = (safe_out - safe_in).max(0.04);
        Self {
            id: Uuid::new_v4().to_string(),
            media_id: media_id.into(),
            timeline_in: safe_in,
            timeline_out: safe_in + dur,
            source_in: 0.0,
            source_out: Some(dur),
            ..Default::default()
        }
    }

    pub fn apply_pan_zoom_preset(&mut self, preset: PanZoomPreset) {
        let dur = self.duration().max(0.1);
        match preset {
            PanZoomPreset::None => {
                self.keyframes.remove("scale");
                self.keyframes.remove("pos_x");
                self.keyframes.remove("pos_y");
                self.scale = 1.0;
                self.pos_x = 0.0;
                self.pos_y = 0.0;
            }
            PanZoomPreset::ZoomIn => {
                self.pos_x = 0.0;
                self.pos_y = 0.0;
                self.keyframes.insert(
                    "scale".to_string(),
                    vec![
                        Keyframe::new(0.0, 1.0, Interpolation::EaseInOut),
                        Keyframe::new(dur, 1.25, Interpolation::EaseInOut),
                    ],
                );
            }
            PanZoomPreset::ZoomOut => {
                self.pos_x = 0.0;
                self.pos_y = 0.0;
                self.keyframes.insert(
                    "scale".to_string(),
                    vec![
                        Keyframe::new(0.0, 1.25, Interpolation::EaseInOut),
                        Keyframe::new(dur, 1.0, Interpolation::EaseInOut),
                    ],
                );
            }
            PanZoomPreset::PanLeft => {
                self.keyframes.insert(
                    "scale".to_string(),
                    vec![Keyframe::new(0.0, 1.15, Interpolation::Linear)],
                );
                self.keyframes.insert(
                    "pos_x".to_string(),
                    vec![
                        Keyframe::new(0.0, 60.0, Interpolation::EaseInOut),
                        Keyframe::new(dur, -60.0, Interpolation::EaseInOut),
                    ],
                );
            }
            PanZoomPreset::PanRight => {
                self.keyframes.insert(
                    "scale".to_string(),
                    vec![Keyframe::new(0.0, 1.15, Interpolation::Linear)],
                );
                self.keyframes.insert(
                    "pos_x".to_string(),
                    vec![
                        Keyframe::new(0.0, -60.0, Interpolation::EaseInOut),
                        Keyframe::new(dur, 60.0, Interpolation::EaseInOut),
                    ],
                );
            }
            PanZoomPreset::DramaticZoom => {
                self.pos_x = 0.0;
                self.pos_y = 0.0;
                self.keyframes.insert(
                    "scale".to_string(),
                    vec![
                        Keyframe::new(0.0, 1.0, Interpolation::EaseInOut),
                        Keyframe::new(dur, 1.5, Interpolation::EaseInOut),
                    ],
                );
            }
        }
    }

    pub fn duration(&self) -> f64 {
        (self.timeline_out - self.timeline_in).max(0.0)
    }

    pub fn has_speed_ramp(&self) -> bool {
        self.keyframes.get("speed").is_some_and(|k| !k.is_empty())
    }

    pub fn effective_source_out(&self) -> f64 {
        match self.source_out {
            Some(so) => so,
            None => {
                if let Some(kfs) = self.keyframes.get("speed").filter(|k| !k.is_empty()) {
                    self.source_in
                        + crate::keyframe::integrate_keyframes(kfs, self.duration(), self.speed)
                } else {
                    self.source_in + self.duration() * self.speed
                }
            }
        }
    }

    pub fn map_timeline_to_source(&self, timeline_time: f64) -> f64 {
        let offset = (timeline_time - self.timeline_in).max(0.0);
        let src_delta = if let Some(kfs) = self.keyframes.get("speed").filter(|k| !k.is_empty()) {
            crate::keyframe::integrate_keyframes(kfs, offset, self.speed)
        } else {
            offset * self.speed
        };
        if !self.reverse {
            self.source_in + src_delta
        } else {
            let src_out = self.effective_source_out();
            (src_out - src_delta).max(0.0)
        }
    }

    pub fn apply_speed_ramp_preset(&mut self, preset: &str) {
        let dur = self.duration().max(0.2);
        match preset {
            "none" => {
                self.keyframes.remove("speed");
            }
            "bullet_time" => {
                // Fast -> Slow-Mo in middle -> Fast
                self.keyframes.insert(
                    "speed".to_string(),
                    vec![
                        Keyframe::new(0.0, 1.8, Interpolation::EaseInOut),
                        Keyframe::new(dur * 0.35, 0.35, Interpolation::EaseInOut),
                        Keyframe::new(dur * 0.65, 0.35, Interpolation::EaseInOut),
                        Keyframe::new(dur, 1.8, Interpolation::EaseInOut),
                    ],
                );
            }
            "action_burst" => {
                // Normal -> Fast burst in middle -> Normal
                self.keyframes.insert(
                    "speed".to_string(),
                    vec![
                        Keyframe::new(0.0, 0.8, Interpolation::EaseInOut),
                        Keyframe::new(dur * 0.5, 2.5, Interpolation::EaseInOut),
                        Keyframe::new(dur, 0.8, Interpolation::EaseInOut),
                    ],
                );
            }
            "ramp_up" => {
                self.keyframes.insert(
                    "speed".to_string(),
                    vec![
                        Keyframe::new(0.0, 0.5, Interpolation::EaseIn),
                        Keyframe::new(dur, 2.5, Interpolation::EaseOut),
                    ],
                );
            }
            "ramp_down" => {
                self.keyframes.insert(
                    "speed".to_string(),
                    vec![
                        Keyframe::new(0.0, 2.5, Interpolation::EaseOut),
                        Keyframe::new(dur, 0.4, Interpolation::EaseIn),
                    ],
                );
            }
            _ => {}
        }
    }

    pub const SUPPORTED_TRANSITIONS: &'static [(&'static str, &'static str)] = &[
        ("dip_black", "Siyaha Geçiş (Dip to Black)"),
        ("dip_white", "Beyaza Geçiş (Dip to White)"),
        ("cross_dissolve", "Çapraz Erime (Cross Dissolve)"),
        ("blur_dissolve", "Bulanık Erime (Blur Dissolve)"),
        ("wipe_left", "Sola Süpürme (Wipe Left)"),
        ("wipe_right", "Sağa Süpürme (Wipe Right)"),
        ("luma_wipe", "Parlaklık Süpürme (Luma Wipe)"),
        ("slide_left", "Sola Kayma (Slide Left)"),
        ("slide_right", "Sağa Kayma (Slide Right)"),
        ("whip_pan", "Hızlı Savrulma (Whip Pan)"),
        ("zoom_in", "Yakınlaşma (Zoom In)"),
        ("zoom_out", "Uzaklaşma (Zoom Out)"),
        ("glitch", "Dijital Bozulma (Glitch)"),
        ("light_leak", "Işık Sızıntısı (Light Leak)"),
    ];
}

/// Typed transition kinds mapped uniformly across GPU shader preview and FFmpeg `xfade` export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransitionKind {
    CrossDissolve,
    WipeLeft,
    WipeRight,
    SlideLeft,
    SlideRight,
}

impl TransitionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CrossDissolve => "cross_dissolve",
            Self::WipeLeft => "wipe_left",
            Self::WipeRight => "wipe_right",
            Self::SlideLeft => "slide_left",
            Self::SlideRight => "slide_right",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cross_dissolve" => Some(Self::CrossDissolve),
            "wipe_left" => Some(Self::WipeLeft),
            "wipe_right" => Some(Self::WipeRight),
            "slide_left" => Some(Self::SlideLeft),
            "slide_right" => Some(Self::SlideRight),
            _ => None,
        }
    }

    pub fn xfade_name(self) -> &'static str {
        match self {
            Self::CrossDissolve => "fade",
            Self::WipeLeft => "wipeleft",
            Self::WipeRight => "wiperight",
            Self::SlideLeft => "slideleft",
            Self::SlideRight => "slideright",
        }
    }
}

impl Clip {
    pub fn transition_label(trans: Option<&str>) -> &'static str {
        match trans {
            Some(key) => Self::SUPPORTED_TRANSITIONS
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, l)| *l)
                .unwrap_or("Özel"),
            None => "Yok (Düz)",
        }
    }

    pub fn contains_timeline_time(&self, t: f64) -> bool {
        // Timeline intervals are half-open: [in, out). The out point is the
        // first instant after this clip, not another visible frame.
        self.timeline_in <= t && t < self.timeline_out
    }

    pub fn move_to(&mut self, new_in: f64) {
        let dur = self.duration();
        self.timeline_in = new_in.max(0.0);
        self.timeline_out = self.timeline_in + dur;
    }

    pub fn trim_in(&mut self, new_in: f64) {
        if !new_in.is_finite() || !self.timeline_out.is_finite() {
            return;
        }
        let max_in = (self.timeline_out - 0.04).max(0.0);
        let clamped_in = new_in.clamp(0.0, max_in);
        let dt = clamped_in - self.timeline_in;
        if dt.abs() < 1e-9 {
            return;
        }
        let new_source_edge = self.map_timeline_to_source(clamped_in);
        self.timeline_in = clamped_in;
        if !self.reverse {
            self.source_in = new_source_edge.max(0.0);
        } else {
            self.source_out = Some(new_source_edge.max(self.source_in));
        }
        for list in self.keyframes.values_mut() {
            for kf in list.iter_mut() {
                kf.time -= dt;
            }
        }
        for mask in &mut self.masks {
            for list in mask.keyframes.values_mut() {
                for kf in list.iter_mut() {
                    kf.time -= dt;
                }
            }
        }
    }

    pub fn trim_out(&mut self, new_out: f64) {
        if !new_out.is_finite() {
            return;
        }
        let clamped_out = new_out.max(self.timeline_in + 0.04);
        let new_source_edge = self.map_timeline_to_source(clamped_out);
        self.timeline_out = clamped_out;
        if !self.reverse {
            self.source_out = Some(new_source_edge.max(self.source_in));
        } else {
            self.source_in = new_source_edge.max(0.0);
        }
    }

    /// Changes the playback speed of this clip and proportionally stretches or
    /// shrinks its duration on the timeline, maintaining the same range of source media.
    pub fn change_speed(&mut self, new_speed: f64) {
        if !new_speed.is_finite() {
            return;
        }
        let clamped_speed = new_speed.clamp(0.1, 10.0);
        if (self.speed - clamped_speed).abs() < 1e-6 {
            return;
        }

        // Determine source span covered by this clip BEFORE updating speed
        let old_src_out = self.effective_source_out();
        let src_span = (old_src_out - self.source_in).max(0.04);

        // Adjust timeline_out based on the new speed
        let new_dur = (src_span / clamped_speed).max(0.04);
        self.timeline_out = self.timeline_in + new_dur;
        self.source_out = Some(self.source_in + src_span);
        self.speed = clamped_speed;
    }

    pub fn get_property_at_time(&self, prop: &str, clip_time: f64) -> f64 {
        let default_val = match prop {
            "pos_x" => self.pos_x,
            "pos_y" => self.pos_y,
            "scale" => self.scale,
            "opacity" => self.opacity,
            "rotation" => self.rotation,
            "volume" => self.volume,
            "speed" => self.speed,
            "brightness" => self.brightness,
            "contrast" => self.contrast,
            "saturation" => self.saturation,
            "gamma" => self.gamma,
            "temperature" => self.temperature,
            "tint" => self.tint,
            _ => 0.0,
        };

        if let Some(kfs) = self.keyframes.get(prop) {
            if !kfs.is_empty() {
                return interpolate_keyframes(kfs, clip_time, default_val);
            }
        }
        default_val
    }

    pub fn add_keyframe(
        &mut self,
        prop: &str,
        time: f64,
        value: f64,
        interpolation: Interpolation,
    ) {
        let list = self.keyframes.entry(prop.to_string()).or_default();
        // Remove existing keyframe if very close
        list.retain(|k| (k.time - time).abs() > 0.04);
        list.push(Keyframe::new(time, value, interpolation));
        list.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    pub fn remove_keyframe(&mut self, prop: &str, time: f64, tolerance: f64) -> bool {
        if let Some(list) = self.keyframes.get_mut(prop) {
            let orig_len = list.len();
            list.retain(|k| (k.time - time).abs() > tolerance);
            return list.len() < orig_len;
        }
        false
    }

    pub fn has_keyframes(&self, prop: Option<&str>) -> bool {
        match prop {
            Some(p) => self.keyframes.get(p).is_some_and(|list| !list.is_empty()),
            None => self.keyframes.values().any(|list| !list.is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clip_visibility_excludes_out_point() {
        let clip = Clip::new("frame", 1.0, 3.0);
        assert!(!clip.contains_timeline_time(0.999));
        assert!(clip.contains_timeline_time(1.0));
        assert!(clip.contains_timeline_time(2.999));
        assert!(!clip.contains_timeline_time(3.0));
        assert!(!clip.contains_timeline_time(3.001));
    }

    #[test]
    fn test_clip_source_mapping_forward_and_reverse() {
        let mut c = Clip::new("m1", 2.0, 6.0);
        c.source_in = 1.0;
        c.source_out = Some(5.0);
        assert_eq!(c.map_timeline_to_source(2.0), 1.0);
        assert_eq!(c.map_timeline_to_source(4.0), 3.0);
        assert_eq!(c.map_timeline_to_source(6.0), 5.0);

        // Speed 2.0x
        c.speed = 2.0;
        c.timeline_in = 0.0;
        c.timeline_out = 2.0;
        c.source_in = 0.0;
        c.source_out = Some(4.0);
        assert_eq!(c.map_timeline_to_source(0.0), 0.0);
        assert_eq!(c.map_timeline_to_source(1.0), 2.0);
        assert_eq!(c.map_timeline_to_source(2.0), 4.0);

        // Reverse 1.0x
        c.speed = 1.0;
        c.reverse = true;
        c.timeline_in = 0.0;
        c.timeline_out = 3.0;
        c.source_in = 5.0;
        c.source_out = Some(8.0);
        assert_eq!(c.map_timeline_to_source(0.0), 8.0);
        assert_eq!(c.map_timeline_to_source(1.0), 7.0);
        assert_eq!(c.map_timeline_to_source(3.0), 5.0);
    }

    #[test]
    fn test_clip_keyframes() {
        let mut c = Clip::new("m1", 0.0, 4.0);
        assert!(!c.has_keyframes(None));
        c.add_keyframe("opacity", 0.0, 1.0, Interpolation::Linear);
        c.add_keyframe("opacity", 2.0, 0.2, Interpolation::Linear);
        c.add_keyframe("opacity", 4.0, 1.0, Interpolation::Linear);
        assert!(c.has_keyframes(Some("opacity")));
        assert!(!c.has_keyframes(Some("scale")));

        assert!((c.get_property_at_time("opacity", 1.0) - 0.6).abs() < 1e-4);
        assert!((c.get_property_at_time("opacity", 2.0) - 0.2).abs() < 1e-4);
    }

    #[test]
    fn test_clip_change_speed_scales_timeline_duration() {
        let mut c = Clip::new("m1", 2.0, 6.0); // duration = 4.0, speed = 1.0
        assert_eq!(c.duration(), 4.0);

        // Slow down to 0.5x -> duration should double to 8.0s
        c.change_speed(0.5);
        assert_eq!(c.speed, 0.5);
        assert_eq!(c.timeline_in, 2.0);
        assert_eq!(c.timeline_out, 10.0);
        assert_eq!(c.duration(), 8.0);
        assert_eq!(c.source_out, Some(4.0));

        // Speed up to 2.0x -> duration should become 4.0 / 2.0 = 2.0s
        c.change_speed(2.0);
        assert_eq!(c.speed, 2.0);
        assert_eq!(c.timeline_in, 2.0);
        assert_eq!(c.timeline_out, 4.0);
        assert_eq!(c.duration(), 2.0);
        assert_eq!(c.source_out, Some(4.0));

        // Back to 1.0x -> duration back to 4.0s
        c.change_speed(1.0);
        assert_eq!(c.speed, 1.0);
        assert_eq!(c.timeline_in, 2.0);
        assert_eq!(c.timeline_out, 6.0);
        assert_eq!(c.duration(), 4.0);
    }

    #[test]
    fn test_pan_zoom_presets() {
        let mut c = Clip::new("m1", 0.0, 4.0);
        c.apply_pan_zoom_preset(PanZoomPreset::ZoomIn);
        assert!(c.has_keyframes(Some("scale")));
        let kfs = c.keyframes.get("scale").unwrap();
        assert_eq!(kfs.len(), 2);
        assert_eq!(kfs[0].value, 1.0);
        assert_eq!(kfs[1].value, 1.25);

        c.apply_pan_zoom_preset(PanZoomPreset::PanLeft);
        assert!(c.has_keyframes(Some("pos_x")));
        let x_kfs = c.keyframes.get("pos_x").unwrap();
        assert_eq!(x_kfs[0].value, 60.0);
        assert_eq!(x_kfs[1].value, -60.0);

        c.apply_pan_zoom_preset(PanZoomPreset::None);
        assert!(!c.has_keyframes(Some("scale")));
        assert!(!c.has_keyframes(Some("pos_x")));
        assert_eq!(c.scale, 1.0);
        assert_eq!(c.pos_x, 0.0);
    }

    #[test]
    fn test_chromakey_and_color_wheels_defaults() {
        let c = Clip::default();
        assert!(c.chromakey.is_none());
        assert!(c.color_wheels.is_none());
        assert!(c.audio_visualizer.is_none());

        let ck = ChromaKeyConfig::default();
        assert!(ck.enabled);
        assert_eq!(ck.key_color, [0, 255, 0]);
        assert_eq!(ck.similarity, 0.25);

        let cw = ColorWheelsConfig::default();
        assert_eq!(cw.lift, [0.0, 0.0, 0.0]);
        assert_eq!(cw.gamma, [1.0, 1.0, 1.0]);
        assert_eq!(cw.gain, [1.0, 1.0, 1.0]);
    }

    #[test]
    fn test_color_label_roundtrip() {
        let mut c = Clip::default();
        assert_eq!(c.color_label, ColorLabel::None);
        c.color_label = ColorLabel::Orange;
        assert_eq!(c.color_label.label(), "Turuncu (Aksiyon / Vurgu)");
        assert_eq!(c.color_label.color_rgb(), Some([249, 115, 22]));

        let json = serde_json::to_string(&c).expect("serialize clip");
        let decoded: Clip = serde_json::from_str(&json).expect("deserialize clip");
        assert_eq!(decoded.color_label, ColorLabel::Orange);
    }

    #[test]
    fn test_motion_title_serialization_roundtrip() {
        let mut overlay = TextOverlay::default();
        assert_eq!(overlay.motion_style, MotionTitleStyle::None);
        assert_eq!(overlay.subtitle_text, None);

        overlay.content = "Ahmet Yılmaz".to_string();
        overlay.subtitle_text = Some("Baş Kurgucu / Director".to_string());
        overlay.motion_style = MotionTitleStyle::LowerThird;

        let clip = Clip {
            text_overlay: Some(overlay),
            ..Default::default()
        };

        let json = serde_json::to_string(&clip).expect("serialize clip with motion title");
        let decoded: Clip =
            serde_json::from_str(&json).expect("deserialize clip with motion title");

        let ov = decoded.text_overlay.unwrap();
        assert_eq!(ov.content, "Ahmet Yılmaz");
        assert_eq!(ov.subtitle_text.as_deref(), Some("Baş Kurgucu / Director"));
        assert_eq!(ov.motion_style, MotionTitleStyle::LowerThird);
    }

    #[test]
    fn test_clip_crop_serialization_roundtrip() {
        let mut clip = Clip::default();
        assert!(!clip.has_crop());
        assert_eq!(clip.crop_left, 0.0);
        assert_eq!(clip.crop_right, 0.0);
        assert_eq!(clip.crop_top, 0.0);
        assert_eq!(clip.crop_bottom, 0.0);

        clip.crop_left = 0.1;
        clip.crop_right = 0.15;
        clip.crop_top = 0.05;
        clip.crop_bottom = 0.2;
        assert!(clip.has_crop());

        let json = serde_json::to_string(&clip).expect("serialize clip with crop");
        let decoded: Clip = serde_json::from_str(&json).expect("deserialize clip with crop");
        assert!(decoded.has_crop());
        assert_eq!(decoded.crop_left, 0.1);
        assert_eq!(decoded.crop_right, 0.15);
        assert_eq!(decoded.crop_top, 0.05);
        assert_eq!(decoded.crop_bottom, 0.2);

        // Test backwards compatibility: json without crop fields deserializes with defaults
        let legacy_json =
            r#"{"id":"test-id","media_id":"media-1","timeline_in":0.0,"timeline_out":5.0}"#;
        let legacy_clip: Clip = serde_json::from_str(legacy_json).expect("deserialize legacy clip");
        assert!(!legacy_clip.has_crop());
        assert_eq!(legacy_clip.crop_left, 0.0);
        assert_eq!(legacy_clip.crop_bottom, 0.0);
    }

    #[test]
    fn test_text_overlay_font_and_styling_defaults() {
        let mut ov = TextOverlay::default();
        assert_eq!(ov.font_family, "Sans-Serif");
        assert!(!ov.bold);
        assert!(!ov.italic);

        ov.font_family = "Impact".to_string();
        ov.bold = true;
        ov.italic = true;

        let json = serde_json::to_string(&ov).unwrap();
        let deserialized: TextOverlay = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.font_family, "Impact");
        assert!(deserialized.bold);
        assert!(deserialized.italic);

        // Backward compatibility: JSON without font fields should deserialize to defaults
        let legacy_json = r#"{"content":"Legacy Title","font_size":40.0}"#;
        let legacy: TextOverlay = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.font_family, "Sans-Serif");
        assert!(!legacy.bold);
        assert!(!legacy.italic);
    }

    #[test]
    fn test_color_presets_and_legacy_serde_compatibility() {
        let legacy_json = r#"{"id":"c1","media_id":"m1","timeline_in":0.0,"timeline_out":5.0,"lut_preset":"monochrome_noir"}"#;
        let legacy_clip: Clip = serde_json::from_str(legacy_json).expect("deserialize legacy clip");
        assert_eq!(legacy_clip.temperature, 0.0);
        assert_eq!(legacy_clip.tint, 0.0);
        assert_eq!(legacy_clip.gamma, 1.0);
        assert_eq!(legacy_clip.wb_preset, WhiteBalancePreset::Custom);
        assert_eq!(legacy_clip.bc_preset, BrightnessContrastPreset::Neutral);
        assert_eq!(legacy_clip.lut_preset, LutPreset::MonochromeNoir);
        assert!(legacy_clip.has_color_adjustments());

        // Also support "monochrome" alias
        let alias_json = r#"{"id":"c2","media_id":"m1","timeline_in":0.0,"timeline_out":5.0,"lut_preset":"monochrome"}"#;
        let alias_clip: Clip =
            serde_json::from_str(alias_json).expect("deserialize monochrome alias");
        assert_eq!(alias_clip.lut_preset, LutPreset::Monochrome);

        let mut clip = Clip::default();
        assert!(!clip.has_color_adjustments());

        clip.apply_wb_preset(WhiteBalancePreset::Tungsten);
        assert!(clip.has_color_adjustments());
        assert_eq!(clip.temperature, -45.0);
        assert_eq!(clip.tint, -4.0);

        clip.apply_bc_preset(BrightnessContrastPreset::CinematicContrast);
        assert_eq!(clip.brightness, -0.03);
        assert_eq!(clip.contrast, 1.32);
        assert_eq!(clip.gamma, 0.90);

        clip.lut_preset = LutPreset::Kodak2383;
        let json = serde_json::to_string(&clip).unwrap();
        let roundtrip: Clip = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.wb_preset, WhiteBalancePreset::Tungsten);
        assert_eq!(
            roundtrip.bc_preset,
            BrightnessContrastPreset::CinematicContrast
        );
        assert_eq!(roundtrip.lut_preset, LutPreset::Kodak2383);
        assert_eq!(roundtrip.temperature, -45.0);
        assert_eq!(roundtrip.gamma, 0.90);

        clip.reset_color_grading();
        assert!(!clip.has_color_adjustments());
    }

    #[test]
    fn test_adjustment_layer_and_trim_in_bounds_no_panic() {
        let mut adj = Clip::new_adjustment_layer(0.0, 0.0);
        assert!(adj.timeline_out >= 0.04);
        adj.trim_in(0.02);
        adj.trim_in(f64::NAN);

        let mut short = Clip {
            timeline_in: 0.0,
            timeline_out: 0.01,
            ..Default::default()
        };
        short.trim_in(0.0);
        assert_eq!(short.timeline_in, 0.0);
    }
}
