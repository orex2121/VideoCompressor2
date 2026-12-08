use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    #[default]
    Original,
    P360,
    P480,
    P720,
    P1080,
    P1440,
    P2160,
    P2880,
    P4320,
}

impl Resolution {
    pub const ALL: [Self; 9] = [
        Self::Original,
        Self::P360,
        Self::P480,
        Self::P720,
        Self::P1080,
        Self::P1440,
        Self::P2160,
        Self::P2880,
        Self::P4320,
    ];

    pub fn size(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::P360 => Some("640x360"),
            Self::P480 => Some("854x480"),
            Self::P720 => Some("1280x720"),
            Self::P1080 => Some("1920x1080"),
            Self::P1440 => Some("2560x1440"),
            Self::P2160 => Some("3840x2160"),
            Self::P2880 => Some("5120x2880"),
            Self::P4320 => Some("7680x4320"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Container {
    #[default]
    Mp4,
    Mkv,
    Mov,
    Webm,
}

impl Container {
    pub const ALL: [Self; 4] = [Self::Mp4, Self::Mkv, Self::Mov, Self::Webm];

    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Mov => "mov",
            Self::Webm => "webm",
        }
    }

    /// `+faststart` only makes sense for QuickTime-style containers.
    pub fn supports_faststart(self) -> bool {
        matches!(self, Self::Mp4 | Self::Mov)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
    Av1,
    Av1Aom,
    Vp9,
    ProRes,
    Dnxhr,
}

impl VideoCodec {
    pub const ALL: [Self; 7] = [
        Self::H264,
        Self::H265,
        Self::Av1,
        Self::Av1Aom,
        Self::Vp9,
        Self::ProRes,
        Self::Dnxhr,
    ];

    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::H264 => "libx264",
            Self::H265 => "libx265",
            Self::Av1 => "libsvtav1",
            Self::Av1Aom => "libaom-av1",
            Self::Vp9 => "libvpx-vp9",
            Self::ProRes => "prores_ks",
            Self::Dnxhr => "dnxhd",
        }
    }

    /// Hardware encoder names differ per vendor and codec generation.
    pub fn hw_name(self, hwaccel: HwAccel) -> Option<&'static str> {
        match (self, hwaccel) {
            (Self::H264, HwAccel::Nvenc) => Some("h264_nvenc"),
            (Self::H265, HwAccel::Nvenc) => Some("hevc_nvenc"),
            (Self::Av1, HwAccel::Nvenc) => Some("av1_nvenc"),
            (Self::H264, HwAccel::Amf) => Some("h264_amf"),
            (Self::H265, HwAccel::Amf) => Some("hevc_amf"),
            (Self::Av1, HwAccel::Amf) => Some("av1_amf"),
            (Self::H264, HwAccel::Qsv) => Some("h264_qsv"),
            (Self::H265, HwAccel::Qsv) => Some("hevc_qsv"),
            (Self::Av1, HwAccel::Qsv) => Some("av1_qsv"),
            _ => None,
        }
    }

    /// Upper end of the encoder's own quality scale; CRF numbers are not comparable
    /// between codecs, only within one scale.
    pub fn quality_max(self) -> u32 {
        match self {
            Self::H264 | Self::H265 => 51,
            Self::Av1 | Self::Av1Aom | Self::Vp9 => 63,
            Self::ProRes | Self::Dnxhr => 5,
        }
    }

    /// ProRes and DNxHR are intra-frame editing codecs: the quality number is their
    /// FFmpeg profile index (bigger = better), and they have no rate control at all.
    /// DNxHR profile 0 is the legacy 8-bit DNxHD that only accepts a handful of exact
    /// frame sizes, so its range starts at 1.
    pub fn profile_range(self) -> Option<(u32, u32)> {
        match self {
            Self::ProRes => Some((0, 5)),
            Self::Dnxhr => Some((1, 5)),
            _ => None,
        }
    }

    /// Quality tiers offered in the preset lineup. The all-intra editing codecs skip
    /// the Low tier: a proxy-grade profile throws away the bit depth and detail that
    /// an intermediate codec is chosen for in the first place, so only the everyday
    /// and the archival editing tier make sense. The lighter profiles stay reachable
    /// through the Custom profile slider.
    pub fn tiers(self) -> &'static [QualityTier] {
        match self {
            Self::ProRes | Self::Dnxhr => &[QualityTier::Normal, QualityTier::Master],
            _ => &QualityTier::ALL,
        }
    }

    /// Encoder brand shown to the user, the way the encoder community names it.
    pub fn brand(self) -> &'static str {
        match self {
            Self::H264 => "x264",
            Self::H265 => "x265",
            Self::Av1 => "SVT-AV1",
            Self::Av1Aom => "aom-AV1",
            Self::Vp9 => "VP9",
            Self::ProRes => "ProRes",
            Self::Dnxhr => "DNxHR",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateMode {
    #[default]
    Crf,
    Cq,
    Vbr,
    Cbr,
}

impl RateMode {
    pub const ALL: [Self; 4] = [Self::Crf, Self::Cq, Self::Vbr, Self::Cbr];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    #[default]
    Source,
    Yuv420P,
    Yuv420P10,
    Yuv422P,
    Yuv444P,
}

impl PixelFormat {
    pub const ALL: [Self; 5] = [
        Self::Source,
        Self::Yuv420P,
        Self::Yuv420P10,
        Self::Yuv422P,
        Self::Yuv444P,
    ];

    pub fn ffmpeg_name(self) -> Option<&'static str> {
        match self {
            Self::Source => None,
            Self::Yuv420P => Some("yuv420p"),
            Self::Yuv420P10 => Some("yuv420p10le"),
            Self::Yuv422P => Some("yuv422p"),
            Self::Yuv444P => Some("yuv444p"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HwAccel {
    #[default]
    Off,
    Nvenc,
    Amf,
    Qsv,
}

impl HwAccel {
    pub const ALL: [Self; 4] = [Self::Off, Self::Nvenc, Self::Amf, Self::Qsv];

    pub fn api(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Nvenc => Some("cuda"),
            Self::Amf => Some("d3d11va"),
            Self::Qsv => Some("qsv"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    #[default]
    Aac,
    Opus,
    Mp3,
    Copy,
}

impl AudioCodec {
    pub const ALL: [Self; 4] = [Self::Aac, Self::Opus, Self::Mp3, Self::Copy];

    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Aac => "aac",
            Self::Opus => "libopus",
            Self::Mp3 => "libmp3lame",
            Self::Copy => "copy",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoudnormMode {
    #[default]
    Off,
    Single,
    Double,
}

impl LoudnormMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Single, Self::Double];
}

/// Speed class of the software AV1/VP9 encoders. `Auto` keeps the built-in defaults;
/// the numbers map to SVT-AV1's `-preset` (0–12) and to libaom/libvpx `-cpu-used`
/// (max 8): lower means a smaller file and much more time, higher means speed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderSpeed {
    #[default]
    Auto,
    S0,
    S1,
    S2,
    S3,
    S4,
    S5,
    S6,
    S7,
    S8,
    S9,
    S10,
    S11,
    S12,
}

impl EncoderSpeed {
    pub const ALL: [Self; 14] = [
        Self::Auto,
        Self::S0,
        Self::S1,
        Self::S2,
        Self::S3,
        Self::S4,
        Self::S5,
        Self::S6,
        Self::S7,
        Self::S8,
        Self::S9,
        Self::S10,
        Self::S11,
        Self::S12,
    ];

    /// The FFmpeg number behind the class; `None` for Auto.
    pub fn value(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::S0 => Some(0),
            Self::S1 => Some(1),
            Self::S2 => Some(2),
            Self::S3 => Some(3),
            Self::S4 => Some(4),
            Self::S5 => Some(5),
            Self::S6 => Some(6),
            Self::S7 => Some(7),
            Self::S8 => Some(8),
            Self::S9 => Some(9),
            Self::S10 => Some(10),
            Self::S11 => Some(11),
            Self::S12 => Some(12),
        }
    }

    /// Only software AV1/VP9 encoders have this knob; hardware ones decide by themselves.
    pub fn applies(codec: VideoCodec, hwaccel: HwAccel) -> bool {
        match codec {
            VideoCodec::Av1Aom | VideoCodec::Vp9 => true,
            VideoCodec::Av1 => codec.hw_name(hwaccel).is_none(),
            _ => false,
        }
    }
}

/// The complete encoding recipe of one preset (or of the left-column Custom mode).
/// `#[serde(default)]` lets configs written by older builds — which lacked newer fields
/// entirely — keep loading instead of failing on the first missing key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncodeSettings {
    pub container: Container,
    pub codec: VideoCodec,
    pub rate_mode: RateMode,
    /// CRF/CQ quality value when the mode is quality-based, kbit/s when it is CBR.
    pub quality: u32,
    pub min_kbps: u32,
    pub max_kbps: u32,
    pub resolution: Resolution,
    /// 0 keeps the source frame rate.
    pub fps: u32,
    pub pixel_format: PixelFormat,
    /// Keyframe interval in seconds; 0 leaves it to the encoder.
    pub gop_seconds: u32,
    pub hwaccel: HwAccel,
    /// Speed class of the software AV1/VP9 encoders; old configs get Auto.
    #[serde(default)]
    pub speed_class: EncoderSpeed,
    pub faststart: bool,
    pub strip_metadata: bool,
    pub keep_chapters: bool,
    pub audio_enabled: bool,
    pub audio_codec: AudioCodec,
    /// kbit/s; 0 lets FFmpeg choose.
    pub audio_bitrate: u32,
    /// 0 keeps the source channel layout.
    pub audio_channels: u32,
    pub multi_audio: bool,
    pub loudnorm: LoudnormMode,
    /// Extra FFmpeg keys picked from the key list; several can be checked at once.
    /// Configs saved earlier stored one `extra_key` string — the alias folds it into
    /// the list on load, so shipped presets keep working and the next save migrates.
    #[serde(
        default,
        alias = "extra_key",
        deserialize_with = "deserialize_extra_keys"
    )]
    pub extra_keys: Vec<String>,
    /// Empty keeps the source folder.
    pub save_folder: String,
    /// Empty (with the source folder) overwrites the source file.
    pub name_prefix: String,
    /// When set, the affix above is appended after the name instead of
    /// prepended before it (the extension still stays at the end).
    #[serde(default)]
    pub name_is_postfix: bool,
}

impl Default for EncodeSettings {
    fn default() -> Self {
        Self {
            container: Container::Mp4,
            codec: VideoCodec::H264,
            rate_mode: RateMode::Crf,
            quality: 24,
            min_kbps: 2_000,
            max_kbps: 6_000,
            resolution: Resolution::Original,
            fps: 0,
            pixel_format: PixelFormat::Source,
            gop_seconds: 0,
            hwaccel: HwAccel::Off,
            speed_class: EncoderSpeed::Auto,
            faststart: true,
            strip_metadata: true,
            keep_chapters: true,
            audio_enabled: true,
            audio_codec: AudioCodec::Aac,
            audio_bitrate: 192,
            audio_channels: 0,
            multi_audio: false,
            loudnorm: LoudnormMode::Off,
            extra_keys: Vec::new(),
            save_folder: String::new(),
            name_prefix: "compressed-".to_owned(),
            name_is_postfix: false,
        }
    }
}

/// The three shipped quality tiers, the same for every codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityTier {
    /// Maximum compression, watchable quality.
    Low,
    /// Balanced quality and bitrate.
    Normal,
    /// Editing-grade: visually lossless, 10-bit so gradients stay smooth.
    Master,
}

impl QualityTier {
    pub const ALL: [Self; 3] = [Self::Low, Self::Normal, Self::Master];

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Normal => "Normal",
            Self::Master => "Мастер",
        }
    }
}

/// CRF, speed keys and 10-bit flag of one tier for one encoder, taken from measured
/// 720p encode runs (output size vs SSIM against a lossless source) and FFmpeg wiki
/// anchors. The CRF scales differ per codec, which is exactly why tiers are per codec.
fn tier_recipe(codec: VideoCodec, tier: QualityTier) -> (u32, &'static str, bool) {
    match (codec, tier) {
        // x264: wiki — 23 default, 17–18 visually lossless, +6 CRF halves the bitrate.
        (VideoCodec::H264, QualityTier::Low) => (30, "-preset slow", false),
        (VideoCodec::H264, QualityTier::Normal) => (24, "-preset slow", false),
        (VideoCodec::H264, QualityTier::Master) => (16, "-preset slow", true),
        // x265: wiki — CRF 28 default ≈ x264 CRF 23, so the scale shifts by ~5.
        (VideoCodec::H265, QualityTier::Low) => (33, "-preset slow", false),
        (VideoCodec::H265, QualityTier::Normal) => (28, "-preset slow", false),
        (VideoCodec::H265, QualityTier::Master) => (20, "-preset slow", true),
        // SVT-AV1: CRF 0–63; preset 0–13 (higher = faster), the FFmpeg default preset
        // is a poor trade-off, so every tier pins one.
        (VideoCodec::Av1, QualityTier::Low) => (40, "", false),
        // Subjective VQ tuning preserves face, hair and fabric detail better than SVT's
        // legacy PSNR-oriented default. CRF scales are codec-specific: on the reference
        // 1080p50 clip CRF 34 was both smaller and higher-VMAF than VP9 Low at CRF 36.
        (VideoCodec::Av1, QualityTier::Normal) => (34, "-svtav1-params tune=0:enable-tf=0", false),
        (VideoCodec::Av1, QualityTier::Master) => (20, "", true),
        // libaom-av1: best quality per byte but the slowest; cpu-used 0–8 (lower = better).
        (VideoCodec::Av1Aom, QualityTier::Low) => (40, "-cpu-used 4 -row-mt 1", false),
        (VideoCodec::Av1Aom, QualityTier::Normal) => (30, "-cpu-used 3 -row-mt 1", false),
        (VideoCodec::Av1Aom, QualityTier::Master) => (16, "-cpu-used 2 -row-mt 1", true),
        // VP9: wiki — `-crf` only works together with `-b:v 0` (added by the recipe
        // itself), recommended CRF 15–35, cpu-used 4–5 disables RDO so tiers stay ≤3.
        (VideoCodec::Vp9, QualityTier::Low) => (36, "-cpu-used 3 -row-mt 1", false),
        (VideoCodec::Vp9, QualityTier::Normal) => (30, "-cpu-used 3 -row-mt 1", false),
        (VideoCodec::Vp9, QualityTier::Master) => (16, "-cpu-used 2 -row-mt 1", true),
        // ProRes and DNxHR are all-intra editing intermediates: the quality value is
        // the FFmpeg profile index (bigger = better) and the tiers pick the profile
        // that matches each purpose. They mux to MOV, and the encoder picks the right
        // pixel format itself (ProRes refuses 4:2:0 entirely), so no 10-bit flag here.
        // ProRes profiles: 0 proxy, 1 lt, 2 standard/422, 3 hq, 4 4444, 5 4444xq.
        (VideoCodec::ProRes, QualityTier::Low) => (1, "", false),
        (VideoCodec::ProRes, QualityTier::Normal) => (2, "", false),
        (VideoCodec::ProRes, QualityTier::Master) => (3, "", false),
        // DNxHR profiles: 1 lb, 2 sq, 3 hq, 4 hqx (10-bit), 5 444. HQX is the tier
        // the editing workflow (colour grades, neural upscales) actually calls for.
        (VideoCodec::Dnxhr, QualityTier::Low) => (1, "", false),
        (VideoCodec::Dnxhr, QualityTier::Normal) => (3, "", false),
        (VideoCodec::Dnxhr, QualityTier::Master) => (4, "", false),
    }
}

/// The complete researched recipe of one built-in tier preset.
pub fn tier_settings(codec: VideoCodec, tier: QualityTier) -> EncodeSettings {
    let (crf, extra, ten_bit) = tier_recipe(codec, tier);
    let mut settings = EncodeSettings {
        container: match codec {
            VideoCodec::Vp9 => Container::Webm,
            // QuickTime is the native home of both editing intermediates.
            VideoCodec::ProRes | VideoCodec::Dnxhr => Container::Mov,
            _ => Container::Mp4,
        },
        // WebM (the only container VP9 tiers use) rejects AAC, so the preset itself
        // carries Opus and the UI shows the honest recipe.
        audio_codec: match codec {
            VideoCodec::Vp9 => AudioCodec::Opus,
            _ => AudioCodec::Aac,
        },
        codec,
        quality: crf,
        // The researched CRF numbers are software-encoder numbers; a hardware encoder
        // would silently reinterpret them, so the presets pin software encoding.
        hwaccel: HwAccel::Off,
        extra_keys: (!extra.is_empty())
            .then(|| extra.to_owned())
            .into_iter()
            .collect(),
        ..EncodeSettings::default()
    };
    settings.speed_class = match (codec, tier) {
        (VideoCodec::Av1, QualityTier::Low) => EncoderSpeed::S8,
        (VideoCodec::Av1, QualityTier::Normal) => EncoderSpeed::S6,
        (VideoCodec::Av1, QualityTier::Master) => EncoderSpeed::S4,
        _ => EncoderSpeed::Auto,
    };
    if ten_bit {
        // 10-bit is what keeps gradients smooth: 8-bit banding shows up as soon as the
        // clip is colour-graded or re-encoded in an editor.
        settings.pixel_format = PixelFormat::Yuv420P10;
        // Denser keyframes scrub fast in editing software.
        settings.gop_seconds = 2;
    }
    settings
}

/// Preset name as it appears in the left combo, e.g. «SVT-AV1 · Мастер».
pub fn tier_preset_name(codec: VideoCodec, tier: QualityTier) -> String {
    format!("{} · {}", codec.brand(), tier.label())
}

/// Every built-in preset: one row per codec per tier.
pub fn built_in_presets() -> Vec<(String, EncodeSettings)> {
    let mut presets = Vec::new();
    for codec in VideoCodec::ALL {
        for tier in codec.tiers() {
            presets.push((tier_preset_name(codec, *tier), tier_settings(codec, *tier)));
        }
    }
    presets
}

#[derive(Debug)]
pub enum WorkerEvent {
    Log(String),
    Progress(f32),
    PauseChanged(bool),
    ControlError(String),
    Stopped,
    Finished(Result<PathBuf, String>),
}

#[derive(Clone, Copy, Debug)]
pub enum WorkerCommand {
    TogglePause,
    Stop,
}

#[derive(Debug)]
pub struct PreviewImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub struct PreviewPair {
    pub request_id: u64,
    pub original: PreviewImage,
    pub compressed: PreviewImage,
    pub duration_seconds: f64,
    pub fps: f64,
}

/// A ready short clip decoded into numbered JPEG frames on disk.
#[derive(Debug)]
pub struct VideoClip {
    pub request_id: u64,
    pub fps: f64,
    pub frame_count: usize,
    pub start_seconds: f64,
    pub original_dir: PathBuf,
    pub compressed_dir: PathBuf,
}

/// Metadata of the source file for the drop-zone summary.
#[derive(Debug)]
pub struct FileProbe {
    pub request_id: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration_seconds: f64,
    pub audio_hz: Option<u32>,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub duration_us: f64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub audio_hz: Option<u32>,
}

/// Resolve where the finished file goes: folder and prefix come from the settings.
/// An empty affix in the source folder no longer targets the source file (FFmpeg
/// truncates it on open and the encode then fails): the prefix «compress» is
/// substituted instead. Replacing the source deliberately is the per-task
/// «Перезаписать» flow in the app. With `name_is_postfix` the affix is appended
/// after the name instead.
pub fn output_path(input: &Path, settings: &EncodeSettings) -> Result<PathBuf, String> {
    output_path_with_previous(input, settings, None)
}

/// Output name for a fresh encode, with one re-run allowance: when `previous` is
/// the row's own earlier output and the natural first name resolves to exactly
/// that file, return it unchanged so the re-run rewrites it in place (`-y`)
/// instead of piling up a «-2» clone. Any other pre-existing file is somebody
/// else's and still forces the free-name search, so two different tasks that map
/// to the same name never clobber each other.
pub fn output_path_with_previous(
    input: &Path,
    settings: &EncodeSettings,
    previous: Option<&Path>,
) -> Result<PathBuf, String> {
    let stem = input
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "The input file has no valid name".to_owned())?;

    let source_dir = input
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let directory = if settings.save_folder.trim().is_empty() {
        source_dir.clone()
    } else {
        PathBuf::from(settings.save_folder.trim())
    };
    if !directory.is_dir() {
        fs::create_dir_all(&directory)
            .map_err(|error| format!("Could not create the output folder: {error}"))?;
    }

    // Empty affix in the source folder: fall back to «compress» so the original
    // is never opened as the output file. The affix sits in front of the name
    // even in postfix mode, because an empty postfix alone would name the source.
    let raw_prefix = settings.name_prefix.trim();
    let auto_prefix = raw_prefix.is_empty() && directory == source_dir;
    let prefix = if auto_prefix { "compress" } else { raw_prefix };
    let extension = settings.container.extension();
    // Both affixes join the name with a dash, whichever side they sit on,
    // unless the affix already carries one.
    let base = if settings.name_is_postfix && !auto_prefix {
        if prefix.is_empty() || prefix.starts_with('-') {
            format!("{stem}{prefix}")
        } else {
            format!("{stem}-{prefix}")
        }
    } else if prefix.is_empty() || prefix.ends_with('-') {
        format!("{prefix}{stem}")
    } else {
        format!("{prefix}-{stem}")
    };
    let first = directory.join(format!("{base}.{extension}"));
    if !first.exists() || previous == Some(first.as_path()) {
        return Ok(first);
    }

    for suffix in 2..=9_999 {
        let candidate = directory.join(format!("{base}-{suffix}.{extension}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }

    Err("Could not find a free output file name".to_owned())
}

/// Test-only convenience: the no-trim recipe. Production code always goes through
/// `ffmpeg_args_trimmed` with the app's actual trim window.
#[cfg(test)]
pub fn ffmpeg_args(
    input: &Path,
    output: &Path,
    settings: &EncodeSettings,
    fps_hint: f64,
    audio_filter: Option<String>,
) -> Vec<String> {
    ffmpeg_args_trimmed(input, output, settings, fps_hint, audio_filter, None)
}

/// Same recipe bounded to a kept section of the input when `trim` is `Some((start, end))`:
/// an input-side `-ss` seek plus an output-side `-t` length, so the encode produces
/// exactly the trimmed video the in-card player shows.
pub(crate) fn ffmpeg_args_trimmed(
    input: &Path,
    output: &Path,
    settings: &EncodeSettings,
    fps_hint: f64,
    audio_filter: Option<String>,
    trim: Option<(f64, f64)>,
) -> Vec<String> {
    let (seek, len) = match trim {
        Some((start, end)) if end - start > 0.05 => (start.max(0.0), (end - start).max(0.0)),
        _ => (0.0, 0.0),
    };
    let mut args = vec!["-hide_banner".to_owned()];
    if let Some(api) = settings.hwaccel.api() {
        // `-hwaccel` is a decoder option and must precede `-i`; after it FFmpeg reads it
        // as an output-file option and aborts with code -22.
        args.extend(["-hwaccel".to_owned(), api.to_owned()]);
    }
    if seek > 0.005 {
        // `-ss` before `-i` is an input option: FFmpeg fast-seeks to the kept start and
        // resets timestamps, so the output `-t` below counts from there and encodes
        // exactly `len` seconds of the trimmed video.
        args.extend(["-ss".to_owned(), format!("{seek:.3}")]);
    }
    args.extend(["-i".to_owned(), input.to_string_lossy().into_owned()]);
    args.extend(["-map".to_owned(), "0:v:0".to_owned()]);
    if len > 0.0 {
        args.extend(["-t".to_owned(), format!("{len:.3}")]);
    }
    if settings.audio_enabled {
        if !extra_keys_map_audio(settings) {
            let audio_map = if settings.multi_audio {
                "0:a?"
            } else {
                "0:a:0?"
            };
            args.extend(["-map".to_owned(), audio_map.to_owned()]);
        }
    } else {
        args.push("-an".to_owned());
    }

    push_video_options(&mut args, settings, fps_hint);
    push_audio_options(&mut args, settings, audio_filter);

    if settings.strip_metadata {
        args.extend(["-map_metadata".to_owned(), "-1".to_owned()]);
    }
    args.extend([
        "-map_chapters".to_owned(),
        if settings.keep_chapters { "0" } else { "-1" }.to_owned(),
    ]);
    if settings.faststart && settings.container.supports_faststart() {
        args.extend(["-movflags".to_owned(), "+faststart".to_owned()]);
    }
    push_speed_class(&mut args, settings);
    push_extra_keys(&mut args, settings);

    args.extend([
        "-progress".to_owned(),
        "pipe:1".to_owned(),
        "-nostats".to_owned(),
        "-y".to_owned(),
        output.to_string_lossy().into_owned(),
    ]);
    args
}

/// The full video-encoding block, shared by real compression, the compare preview and
/// the size probe so all three show exactly what the chosen settings produce.
fn push_video_options(args: &mut Vec<String>, settings: &EncodeSettings, fps_hint: f64) {
    let encoder = settings
        .codec
        .hw_name(settings.hwaccel)
        .unwrap_or(settings.codec.ffmpeg_name());
    args.extend(["-c:v".to_owned(), encoder.to_owned()]);
    push_rate_control(args, settings);

    if let Some(size) = settings.resolution.size() {
        args.extend(["-s".to_owned(), size.to_owned()]);
    }
    if settings.fps > 0 {
        args.extend(["-r".to_owned(), settings.fps.to_string()]);
    }
    if settings.gop_seconds > 0 {
        let frames = (fps_hint.max(1.0) * f64::from(settings.gop_seconds))
            .round()
            .max(1.0) as u32;
        args.extend(["-g".to_owned(), frames.to_string()]);
    }
    match settings.pixel_format.ffmpeg_name() {
        Some(pixels) => args.extend(["-pix_fmt".to_owned(), pixels.to_owned()]),
        // DNxHR never accepts the 4:2:0 of common sources and does not negotiate the
        // 10-bit formats its HQX/444 profiles demand — an 8-bit intermediate aborts
        // the encoder at open, so pin the right one. ProRes picks yuv422p10le itself.
        None if settings.codec == VideoCodec::Dnxhr => {
            let (min, max) = settings.codec.profile_range().unwrap_or((1, 5));
            let pixels = match settings.quality.clamp(min, max) {
                4 => "yuv422p10le",
                5 => "yuv444p10le",
                _ => "yuv422p",
            };
            args.extend(["-pix_fmt".to_owned(), pixels.to_owned()]);
        }
        None => {}
    }
    args.extend(["-vf".to_owned(), "pad=ceil(iw/2)*2:ceil(ih/2)*2".to_owned()]);
}

fn push_audio_options(
    args: &mut Vec<String>,
    settings: &EncodeSettings,
    audio_filter: Option<String>,
) {
    if !settings.audio_enabled {
        return;
    }
    // WebM only muxes VP8/VP9/AV1 video with Vorbis/Opus audio: an AAC track makes the
    // muxer refuse the header, which would silently kill the size probe and the compare
    // preview of every VP9 preset. The container decides, so map the incompatible codecs.
    let audio_codec = match (settings.container, settings.audio_codec) {
        (Container::Webm, AudioCodec::Aac | AudioCodec::Mp3) => AudioCodec::Opus,
        (_, codec) => codec,
    };
    args.extend(["-c:a".to_owned(), audio_codec.ffmpeg_name().to_owned()]);
    if audio_codec != AudioCodec::Copy && settings.audio_bitrate > 0 {
        args.extend(["-b:a".to_owned(), format!("{}k", settings.audio_bitrate)]);
    }
    if settings.audio_channels > 0 {
        args.extend(["-ac".to_owned(), settings.audio_channels.to_string()]);
    }
    if let Some(filter) = audio_filter {
        args.extend(["-af".to_owned(), filter]);
    }
}

fn push_rate_control(args: &mut Vec<String>, settings: &EncodeSettings) {
    // Vendor rate-control flags (`-rc`, `-cq`, …) exist only on encoders that are
    // actually hardware-backed; a codec without a hardware variant (libaom-av1) must
    // keep the software flags even when the global hardware toggle is on.
    let hw = settings.codec.hw_name(settings.hwaccel).is_some();
    // All-intra editing codecs have no rate control: the profile *is* the quality.
    if let Some((min, max)) = settings.codec.profile_range() {
        args.extend([
            "-profile:v".to_owned(),
            settings.quality.clamp(min, max).to_string(),
        ]);
        return;
    }
    match settings.rate_mode {
        RateMode::Crf | RateMode::Cq => match settings.hwaccel {
            HwAccel::Nvenc if hw => args.extend([
                "-rc".to_owned(),
                "constqp".to_owned(),
                "-cq".to_owned(),
                settings.quality.to_string(),
            ]),
            HwAccel::Qsv if hw => {
                args.extend(["-global_quality".to_owned(), settings.quality.to_string()])
            }
            HwAccel::Amf if hw => args.extend([
                "-rc".to_owned(),
                "cqp".to_owned(),
                "-qp_min".to_owned(),
                settings.quality.to_string(),
                "-qp_max".to_owned(),
                settings.quality.to_string(),
            ]),
            _ => {
                args.extend(["-crf".to_owned(), settings.quality.to_string()]);
                // Research-backed defaults so the software encoders behave sanely even
                // without extra keys: VP9 ignores `-crf` unless the bitrate target is 0;
                // FFmpeg leaves SVT-AV1 on a bad default preset; libaom defaults to one
                // row-threading-off pass. The speed-class selector owns these knobs when
                // set (push_speed_class), then the default stays out entirely; extra keys
                // are appended later and can still override.
                match settings.codec {
                    VideoCodec::Vp9 => args.extend(["-b:v".to_owned(), "0".to_owned()]),
                    VideoCodec::Av1Aom if settings.speed_class.value().is_none() => {
                        args.extend([
                            "-cpu-used".to_owned(),
                            "4".to_owned(),
                            "-row-mt".to_owned(),
                            "1".to_owned(),
                        ]);
                    }
                    VideoCodec::Av1 if settings.speed_class.value().is_none() => {
                        args.extend(["-preset".to_owned(), "6".to_owned()])
                    }
                    _ => {}
                }
            }
        },
        RateMode::Cbr => {
            let bitrate = format!("{}k", settings.quality);
            args.extend([
                "-b:v".to_owned(),
                bitrate.clone(),
                "-minrate".to_owned(),
                bitrate.clone(),
                "-maxrate".to_owned(),
                bitrate.clone(),
                "-bufsize".to_owned(),
                format!("{}k", settings.quality.saturating_mul(2)),
            ]);
            match settings.hwaccel {
                HwAccel::Nvenc | HwAccel::Amf if hw => {
                    args.extend(["-rc".to_owned(), "cbr".to_owned()]);
                }
                _ => {}
            }
        }
        RateMode::Vbr => {
            let max = format!("{}k", settings.max_kbps);
            args.extend([
                "-b:v".to_owned(),
                max.clone(),
                "-maxrate".to_owned(),
                max.clone(),
                "-minrate".to_owned(),
                format!("{}k", settings.min_kbps),
                "-bufsize".to_owned(),
                format!("{}k", settings.max_kbps.saturating_mul(2)),
            ]);
            match settings.hwaccel {
                HwAccel::Nvenc | HwAccel::Amf if hw => {
                    args.extend(["-rc".to_owned(), "vbr".to_owned()]);
                }
                _ => {}
            }
        }
    }
}

fn loudnorm_tail(filter: &str) -> Vec<String> {
    vec![
        "-map".to_owned(),
        "0:a:0?".to_owned(),
        "-vn".to_owned(),
        "-af".to_owned(),
        filter.to_owned(),
        "-f".to_owned(),
        "null".to_owned(),
        "-".to_owned(),
    ]
}

/// First pass of the two-pass loudness normalisation: measure and report JSON on stderr.
fn measure_loudnorm(ffmpeg: &Path, input: &Path) -> Option<String> {
    let output = hidden_command(ffmpeg)
        .args(["-hide_banner", "-loglevel", "info", "-i"])
        .arg(input)
        .args(loudnorm_tail("loudnorm=print_format=json"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    parse_loudnorm_json(&String::from_utf8_lossy(&output.stderr))
}

/// Rebuild the loudnorm filter with the measured values embedded.
fn parse_loudnorm_json(text: &str) -> Option<String> {
    let field = |name: &str| -> Option<&str> {
        let quoted = format!("\"{name}\"");
        let at = text.rfind(&quoted)? + quoted.len();
        let rest = text.get(at..)?;
        let colon = rest.find(':')?;
        let rest = &rest[colon + 1..];
        let start = rest.find('"')? + 1;
        let end = rest[start..].find('"')?;
        Some(&rest[start..start + end])
    };
    Some(format!(
        "loudnorm=I=-16:TP=-1.5:LRA=11:measured_I={}:measured_TP={}:measured_LRA={}:measured_thresh={}:offset=1:linear=true",
        field("input_i")?,
        field("input_tp")?,
        field("input_lra")?,
        field("input_thresh")?,
    ))
}

pub fn start(
    ffmpeg: PathBuf,
    input: PathBuf,
    output: PathBuf,
    settings: EncodeSettings,
    trim: Option<(f64, f64)>,
    events: Sender<WorkerEvent>,
    controls: Receiver<WorkerCommand>,
) {
    thread::spawn(move || {
        let info = probe_media_info(&ffmpeg, &input).unwrap_or_default();
        // With an input-side `-ss` the encoder's `out_time_us` restarts at zero, so the
        // progress denominator is the trimmed length, not the whole file.
        let duration_us = match trim {
            Some((start, end)) if end - start > 0.05 => Some((end - start) * 1_000_000.0),
            _ => (info.duration_us > 0.0).then_some(info.duration_us),
        };
        let audio_filter = match (settings.loudnorm, settings.audio_enabled) {
            (LoudnormMode::Single, true) => Some("loudnorm=I=-16:TP=-1.5:LRA=11".to_owned()),
            (LoudnormMode::Double, true) => Some(
                measure_loudnorm(&ffmpeg, &input)
                    .unwrap_or_else(|| "loudnorm=I=-16:TP=-1.5:LRA=11".to_owned()),
            ),
            _ => None,
        };
        let args = ffmpeg_args_trimmed(&input, &output, &settings, info.fps, audio_filter, trim);
        let _ = events.send(WorkerEvent::Log(format!(
            "FFmpeg: {}",
            args.iter()
                .map(|arg| if arg.contains(' ') {
                    format!("\"{arg}\"")
                } else {
                    arg.clone()
                })
                .collect::<Vec<_>>()
                .join(" ")
        )));

        let mut child = match hidden_command(&ffmpeg)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let _ = events.send(WorkerEvent::Finished(Err(format!(
                    "Failed to start FFmpeg: {error}"
                ))));
                return;
            }
        };

        let stopped = Arc::new(AtomicBool::new(false));
        let control_stopped = Arc::clone(&stopped);
        let control_events = events.clone();
        let process_id = child.id();
        thread::spawn(move || {
            let mut paused = false;
            while let Ok(command) = controls.recv() {
                match command {
                    WorkerCommand::TogglePause => {
                        let next = !paused;
                        match set_process_suspended(process_id, next) {
                            Ok(()) => {
                                paused = next;
                                let _ = control_events.send(WorkerEvent::PauseChanged(paused));
                            }
                            Err(error) => {
                                let _ = control_events.send(WorkerEvent::ControlError(error));
                            }
                        }
                    }
                    WorkerCommand::Stop => {
                        control_stopped.store(true, Ordering::SeqCst);
                        if let Err(error) = terminate_process(process_id) {
                            control_stopped.store(false, Ordering::SeqCst);
                            let _ = control_events.send(WorkerEvent::ControlError(error));
                            continue;
                        }
                        break;
                    }
                }
            }
        });

        if let Some(stderr) = child.stderr.take() {
            let log_events = events.clone();
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let _ = log_events.send(WorkerEvent::Log(trimmed.to_owned()));
                    }
                }
            });
        }

        if let Some(stdout) = child.stdout.take() {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(value) = line.strip_prefix("out_time_us=")
                    && let (Ok(position), Some(duration)) = (value.parse::<f64>(), duration_us)
                {
                    let progress = (position / duration).clamp(0.0, 1.0) as f32;
                    let _ = events.send(WorkerEvent::Progress(progress));
                }
            }
        }

        match child.wait() {
            Ok(_) if stopped.load(Ordering::SeqCst) => {
                let _ = fs::remove_file(&output);
                let _ = events.send(WorkerEvent::Stopped);
            }
            Ok(status) if status.success() && output.is_file() => {
                let _ = events.send(WorkerEvent::Progress(1.0));
                let _ = events.send(WorkerEvent::Finished(Ok(output)));
            }
            Ok(status) => {
                let _ = fs::remove_file(&output);
                let _ = events.send(WorkerEvent::Finished(Err(format!(
                    "FFmpeg exited with code {}",
                    status.code().unwrap_or(-1)
                ))));
            }
            Err(error) => {
                let _ = fs::remove_file(&output);
                let _ = events.send(WorkerEvent::Finished(Err(format!(
                    "Could not wait for FFmpeg: {error}"
                ))));
            }
        }
    });
}

pub fn probe_file(
    request_id: u64,
    ffmpeg: PathBuf,
    input: PathBuf,
    events: Sender<Result<FileProbe, String>>,
) {
    thread::spawn(move || {
        let result = (|| {
            let info = probe_media_info(&ffmpeg, &input)
                .ok_or_else(|| "FFmpeg could not read the file information".to_owned())?;
            let size_bytes = fs::metadata(&input)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            Ok(FileProbe {
                request_id,
                width: info.width,
                height: info.height,
                fps: info.fps,
                duration_seconds: info.duration_us / 1_000_000.0,
                audio_hz: info.audio_hz,
                size_bytes,
            })
        })();
        let _ = events.send(result);
    });
}

fn probe_media_info(ffmpeg: &Path, input: &Path) -> Option<MediaInfo> {
    let output = hidden_command(ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(input)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (width, height) = parse_resolution(&stderr).unwrap_or((0, 0));
    Some(MediaInfo {
        duration_us: parse_duration_us(&stderr)?,
        fps: parse_fps(&stderr).unwrap_or(30.0),
        width,
        height,
        audio_hz: parse_audio_hz(&stderr),
    })
}

fn parse_resolution(stderr: &str) -> Option<(u32, u32)> {
    stderr
        .lines()
        .find(|line| line.contains("Video:"))?
        .split_whitespace()
        .filter_map(|token| {
            let (width, height) = token.trim_end_matches(',').split_once('x')?;
            let width = width.parse::<u32>().ok()?;
            let height = height.parse::<u32>().ok()?;
            (width >= 16 && height >= 16 && width <= 65_535 && height <= 65_535)
                .then_some((width, height))
        })
        .next()
}

fn parse_audio_hz(stderr: &str) -> Option<u32> {
    let line = stderr.lines().find(|line| line.contains("Audio:"))?;
    line.split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|pair| {
            (pair[1].trim_end_matches(',') == "Hz")
                .then(|| pair[0].parse::<u32>().ok())
                .flatten()
        })
}

fn parse_duration_us(stderr: &str) -> Option<f64> {
    let marker = "Duration: ";
    let start = stderr.find(marker)? + marker.len();
    let value = stderr.get(start..start + 11)?;
    let mut parts = value.split(':');
    let hours = parts.next()?.parse::<f64>().ok()?;
    let minutes = parts.next()?.parse::<f64>().ok()?;
    let seconds = parts.next()?.parse::<f64>().ok()?;
    Some((hours * 3_600.0 + minutes * 60.0 + seconds) * 1_000_000.0)
}

fn parse_fps(stderr: &str) -> Option<f64> {
    stderr
        .lines()
        .find(|line| line.contains("Video:"))?
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|pair| {
            pair[1]
                .starts_with("fps")
                .then(|| parse_rate(pair[0]))
                .flatten()
        })
}

fn parse_rate(value: &str) -> Option<f64> {
    if let Some((numerator, denominator)) = value.split_once('/') {
        let denominator = denominator.parse::<f64>().ok()?;
        (denominator != 0.0).then(|| numerator.parse::<f64>().ok().map(|n| n / denominator))?
    } else {
        value.parse().ok()
    }
}

/// Append the encoder's speed class after the extra key: an explicit choice in the UI
/// outranks the built-in default and any speed key the preset carries (FFmpeg keeps the
/// last occurrence). Hardware encoders have no such knob, so they are skipped.
fn push_speed_class(args: &mut Vec<String>, settings: &EncodeSettings) {
    let Some(value) = settings.speed_class.value() else {
        return;
    };
    if settings.codec.hw_name(settings.hwaccel).is_some() {
        return;
    }
    match settings.codec {
        VideoCodec::Av1 => args.extend(["-preset".to_owned(), value.to_string()]),
        // libaom and libvpx stop at cpu-used 8; row-mt keeps them multi-threaded.
        VideoCodec::Av1Aom | VideoCodec::Vp9 => {
            let value = value.min(8);
            args.extend([
                "-cpu-used".to_owned(),
                value.to_string(),
                "-row-mt".to_owned(),
                "1".to_owned(),
            ]);
        }
        _ => {}
    }
}

/// Append the checked extra keys, dropping the ones other options already emit. A key
/// is a duplicate when its whole token sequence is already in the command (faststart,
/// strip-metadata, the `-an` of a muted soundtrack) or when it repeats the speed knob
/// that the explicit speed-class selector owns — appending it again would start a
/// last-occurrence fight between the key and the UI instead of just obeying the UI.
fn push_extra_keys(args: &mut Vec<String>, settings: &EncodeSettings) {
    let speed_flags: &[&str] = match settings.codec {
        // The selector owns the knob only when it is not on Auto and the encoder is
        // software — hardware encoders never get one (see push_speed_class).
        _ if settings.speed_class.value().is_none()
            || settings.codec.hw_name(settings.hwaccel).is_some() =>
        {
            &[]
        }
        VideoCodec::Av1 => &["-preset"],
        VideoCodec::Av1Aom | VideoCodec::Vp9 => &["-cpu-used"],
        _ => &[],
    };
    for key in &settings.extra_keys {
        let mut tokens: Vec<String> = key.split_whitespace().map(str::to_owned).collect();
        let Some(lead) = tokens.first().map(String::as_str) else {
            continue;
        };
        if speed_flags.contains(&lead) {
            continue;
        }
        // A bare audio map like the checkbox's `-map 0:a` aborts the encode on a
        // video without any audio stream. Make it optional, the way every map the
        // app itself emits already is.
        if lead == "-map"
            && let Some(spec) = tokens.get_mut(1)
            && spec.contains(":a")
            && !spec.ends_with('?')
        {
            spec.push('?');
        }
        if args
            .windows(tokens.len())
            .any(|window| window.iter().zip(&tokens).all(|(have, want)| have == want))
        {
            continue;
        }
        args.extend(tokens);
    }
}

/// True when the user's extra keys already map audio themselves — the `-map 0:a`
/// «all audio tracks» checkbox does. The default audio map must then step aside:
/// two maps selecting overlapping streams make FFmpeg write each one twice, so a
/// single-track file gains an identical second track and a multi-track file gains
/// a copy of every track. With the default map dropped the key alone owns mapping:
/// one track in, one out; every track in, every track out.
fn extra_keys_map_audio(settings: &EncodeSettings) -> bool {
    settings.extra_keys.iter().any(|key| {
        let mut tokens = key.split_whitespace();
        tokens.next() == Some("-map") && tokens.next().is_some_and(|spec| spec.contains(":a"))
    })
}

/// Older configs stored the extra key as a single string; the field is a list now.
/// This folds one form into the other so shipped configs keep loading.
fn deserialize_extra_keys<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(key) if !key.trim().is_empty() => vec![key],
        OneOrMany::One(_) => Vec::new(),
        OneOrMany::Many(keys) => keys,
    })
}

/// Encode tail for a compare preview: the exact same video options as final compression.
/// Slow presets intentionally make preview generation slow; substituting another preset
/// would make texture and detail comparison misleading.
fn preview_encode_tail(settings: &EncodeSettings, fps_hint: f64) -> Vec<String> {
    // The preview used to rely on FFmpeg auto-selecting the video stream. That dies
    // the moment an extra key brings its own `-map` (the «all audio tracks» checkbox
    // does): any explicit map switches auto-selection off entirely, and with `-an`
    // silencing audio too the muxer gets no stream at all and refuses the file.
    // Mapping the video by hand keeps the one-frame compare encode alive.
    let mut tail = vec!["-map".to_owned(), "0:v:0?".to_owned(), "-an".to_owned()];
    push_video_options(&mut tail, settings, fps_hint);
    push_speed_class(&mut tail, settings);
    push_extra_keys(&mut tail, settings);
    tail
}

/// Container for the throwaway preview encode: VP9 does not mux into MP4 reliably.
fn preview_container(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Vp9 => "webm",
        _ => "mp4",
    }
}

// A thread-entry spawner: every parameter is one independent piece of the job.
#[allow(clippy::too_many_arguments)]
pub fn start_preview(
    request_id: u64,
    ffmpeg: PathBuf,
    input: PathBuf,
    settings: EncodeSettings,
    position: f32,
    trim: Option<(f64, f64)>,
    cancel: Arc<AtomicBool>,
    events: Sender<Result<PreviewPair, String>>,
) {
    thread::spawn(move || {
        let result = generate_preview(
            request_id, &ffmpeg, &input, &settings, position, trim, &cancel,
        );
        let _ = events.send(result);
    });
}

/// Estimated output size from a trial encode with the real recipe.
pub struct SizeProbe {
    pub request_id: u64,
    pub estimated_bytes: u64,
}

pub fn start_size_probe(
    request_id: u64,
    ffmpeg: PathBuf,
    input: PathBuf,
    settings: EncodeSettings,
    trim: Option<(f64, f64)>,
    events: Sender<Result<SizeProbe, String>>,
) {
    thread::spawn(move || {
        let result =
            estimate_output_size(&ffmpeg, &input, &settings, trim).map(|estimated_bytes| {
                SizeProbe {
                    request_id,
                    estimated_bytes,
                }
            });
        let _ = events.send(result);
    });
}

/// The section of the media the trim handles keep, clamped to the real duration:
/// `(0.0, duration)` when there is no trim, so every windowed caller reads one tuple.
fn trim_window(duration: f64, trim: Option<(f64, f64)>) -> (f64, f64) {
    match trim {
        Some((start, end)) if end - start > 0.05 => (
            start.clamp(0.0, duration),
            end.clamp(0.0, duration).max(start),
        ),
        _ => (0.0, duration),
    }
}

/// Trial windows for one size probe: sampled seconds spread evenly over the kept
/// section, `(start, length)` each. On heterogeneous content (a stream capture, say)
/// the cost of an encoded second swings several-fold over the file — measured on a
/// real 3 h recording, 2-second windows along it ranged from 151 KB to 938 KB — so a
/// single window at the head, as the first version did, can miss the true average by
/// 2x and more. Slow software encoders (VP9, aom-AV1) get a smaller total budget:
/// a probe must stay a probe.
fn probe_windows(duration: f64, codec: VideoCodec) -> Vec<(f64, f64)> {
    let slow = matches!(codec, VideoCodec::Vp9 | VideoCodec::Av1Aom);
    let total = duration.min(if slow { 6.0 } else { 12.0 });
    let count = if duration <= 3.0 {
        1
    } else if duration <= 12.0 {
        2
    } else if duration <= 120.0 {
        3
    } else {
        4
    };
    let len = total / count as f64;
    (0..count)
        .map(|i| {
            let center = duration * (i as f64 + 0.5) / count as f64;
            (
                (center - len / 2.0).clamp(0.0, (duration - len).max(0.0)),
                len,
            )
        })
        .collect()
}

/// Encode short windows spread over the kept section with the exact compression
/// recipe and scale the measured bytes to the section's length: the only honest
/// estimate for CRF/CQ encoders.
fn estimate_output_size(
    ffmpeg: &Path,
    input: &Path,
    settings: &EncodeSettings,
    trim: Option<(f64, f64)>,
) -> Result<u64, String> {
    let media = probe_media_info(ffmpeg, input).unwrap_or_default();
    let (base, end) = trim_window(media.duration_us / 1_000_000.0, trim);
    let duration = end - base;
    if duration <= 0.0 {
        return Err("Could not determine the video duration".to_owned());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("System clock error: {error}"))?
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("stable-video-size-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create size probe directory: {error}"))?;

    let outcome = (|| {
        let output_path = directory.join(format!("estimate.{}", settings.container.extension()));
        let windows = probe_windows(duration, settings.codec);
        let mut sampled = 0.0f64;
        let mut file_bytes = 0u64;
        for (offset, seconds) in &windows {
            let mut args = vec![
                "-hide_banner".to_owned(),
                "-loglevel".to_owned(),
                "error".to_owned(),
                "-t".to_owned(),
                format!("{seconds:.3}"),
            ];
            if let Some(api) = settings.hwaccel.api() {
                args.extend(["-hwaccel".to_owned(), api.to_owned()]);
            }
            // Sample inside the kept section, right where compression will run.
            let seek = base + offset;
            if seek > 0.005 {
                args.extend(["-ss".to_owned(), format!("{seek:.3}")]);
            }
            args.extend([
                "-i".to_owned(),
                input.to_string_lossy().into_owned(),
                "-map".to_owned(),
                "0:v:0".to_owned(),
            ]);
            if settings.audio_enabled {
                // Same guard as the real encode: an audio-mapping extra key replaces the
                // default map, so the probe measures the recipe compression will run.
                if !extra_keys_map_audio(settings) {
                    args.extend(["-map".to_owned(), "0:a:0?".to_owned()]);
                }
            } else {
                args.push("-an".to_owned());
            }
            push_video_options(&mut args, settings, media.fps);
            // The probe must pay the price of the same speed class and of the same extra
            // keys as the real encode, otherwise it measures a different recipe than
            // compression will run.
            push_speed_class(&mut args, settings);
            push_extra_keys(&mut args, settings);
            push_audio_options(&mut args, settings, None);
            args.extend(["-y".to_owned(), output_path.to_string_lossy().into_owned()]);

            let status = hidden_command(ffmpeg)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|error| format!("Could not run the size probe: {error}"))?;
            if !status.status.success() {
                return Err(format!(
                    "FFmpeg size probe failed: {}",
                    String::from_utf8_lossy(&status.stderr).trim()
                ));
            }
            // The window file is replaced on the next round (`-y`), so measure it now.
            file_bytes += fs::metadata(&output_path)
                .map_err(|error| format!("Could not read the size probe output: {error}"))?
                .len();
            sampled += seconds;
        }
        Ok((file_bytes as f64 * (duration / sampled)).round() as u64)
    })();

    let _ = fs::remove_dir_all(&directory);
    outcome
}

fn generate_preview(
    request_id: u64,
    ffmpeg: &Path,
    input: &Path,
    settings: &EncodeSettings,
    position: f32,
    trim: Option<(f64, f64)>,
    cancel: &AtomicBool,
) -> Result<PreviewPair, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("System clock error: {error}"))?
        .as_nanos();
    let directory = std::env::temp_dir().join(format!(
        "stable-video-preview-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create preview directory: {error}"))?;

    let result = (|| {
        check_cancelled(cancel)?;
        let original_path = directory.join("original.png");
        let encoded_path =
            directory.join(format!("compressed.{}", preview_container(settings.codec)));
        let compressed_path = directory.join("compressed.png");
        let media = probe_media_info(ffmpeg, input).unwrap_or_default();
        check_cancelled(cancel)?;
        // The slider position walks the kept section, not the whole file.
        let (base, end) = trim_window(media.duration_us / 1_000_000.0, trim);
        let timestamp = base + preview_timestamp((end - base).max(0.05) * 1_000_000.0, position);
        let seek = format!("{timestamp:.3}");

        run_ffmpeg_cancellable(
            ffmpeg,
            ["-hide_banner", "-loglevel", "error", "-ss", &seek, "-i"],
            input,
            &[
                "-frames:v",
                "1",
                "-an",
                "-y",
                original_path.to_string_lossy().as_ref(),
            ],
            cancel,
        )?;
        check_cancelled(cancel)?;

        let mut encode_tail = vec!["-frames:v".to_owned(), "1".to_owned()];
        encode_tail.extend(preview_encode_tail(settings, media.fps));
        encode_tail.extend(["-y".to_owned(), encoded_path.to_string_lossy().into_owned()]);
        let mut encode = hidden_command(ffmpeg);
        encode.args(["-hide_banner", "-loglevel", "error", "-ss", &seek, "-i"]);
        encode.arg(input).args(&encode_tail);
        run_command_cancellable(&mut encode, cancel, "preview encoding")?;
        check_cancelled(cancel)?;

        run_ffmpeg_cancellable(
            ffmpeg,
            ["-hide_banner", "-loglevel", "error", "-i"],
            &encoded_path,
            &[
                "-frames:v",
                "1",
                "-an",
                "-y",
                compressed_path.to_string_lossy().as_ref(),
            ],
            cancel,
        )?;

        Ok(PreviewPair {
            request_id,
            original: load_preview_image(&original_path)?,
            compressed: load_preview_image(&compressed_path)?,
            // Slider labels are relative to the kept section — the same window the
            // preview sampled from.
            duration_seconds: (end - base).max(0.05),
            fps: media.fps,
        })
    })();

    let _ = fs::remove_dir_all(directory);
    result
}

pub const CLIP_SECONDS: f64 = 15.0;
/// Compare clips keep near-native detail: a 1280 px cap visibly softened 1080p video
/// next to the sharp full-resolution PNG stills, so clips decode at up to 1920 px —
/// still within one 30 fps frame budget on the main decode bench (≈9 ms per side).
const CLIP_MAX_WIDTH: u32 = 1920;
const CLIP_MAX_FPS: f64 = 30.0;

// A thread-entry spawner: every parameter is one independent piece of the job.
#[allow(clippy::too_many_arguments)]
pub fn start_video_clip(
    request_id: u64,
    ffmpeg: PathBuf,
    input: PathBuf,
    settings: EncodeSettings,
    position: f32,
    trim: Option<(f64, f64)>,
    cancel: Arc<AtomicBool>,
    events: Sender<Result<VideoClip, String>>,
) {
    thread::spawn(move || {
        let result = generate_video_clip(
            request_id, &ffmpeg, &input, &settings, position, trim, &cancel,
        );
        let _ = events.send(result);
    });
}

fn generate_video_clip(
    request_id: u64,
    ffmpeg: &Path,
    input: &Path,
    settings: &EncodeSettings,
    position: f32,
    trim: Option<(f64, f64)>,
    cancel: &AtomicBool,
) -> Result<VideoClip, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("System clock error: {error}"))?
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("stable-video-clip-{}-{stamp}", std::process::id()));
    let original_dir = directory.join("original");
    let compressed_dir = directory.join("compressed");
    fs::create_dir_all(&original_dir)
        .map_err(|error| format!("Could not create clip directory: {error}"))?;
    fs::create_dir_all(&compressed_dir)
        .map_err(|error| format!("Could not create clip directory: {error}"))?;

    let result = (|| {
        check_cancelled(cancel)?;
        let media = probe_media_info(ffmpeg, input).unwrap_or_default();
        // The clip lives inside the kept section only, and never runs past its end.
        let (base, end) = trim_window(media.duration_us / 1_000_000.0, trim);
        let start_seconds =
            base + preview_timestamp((end - base).max(0.05) * 1_000_000.0, position);
        let length = CLIP_SECONDS.min((end - start_seconds).max(0.0));
        if length <= 0.0 {
            return Err("The video is too short for a clip preview".to_owned());
        }
        let fps = media.fps.clamp(1.0, CLIP_MAX_FPS);
        let start = format!("{start_seconds:.3}");
        let length = format!("{length:.3}");
        let frames = format!("fps={fps:.4},scale='min({CLIP_MAX_WIDTH},iw)':-2");

        run_ffmpeg_cancellable(
            ffmpeg,
            [
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &start,
                "-t",
                &length,
                "-i",
            ],
            input,
            &[
                "-an",
                "-vf",
                &frames,
                "-q:v",
                "1",
                "-y",
                original_dir
                    .join("frame_%04d.jpg")
                    .to_str()
                    .unwrap_or_default(),
            ],
            cancel,
        )?;
        check_cancelled(cancel)?;

        let segment = directory.join(format!("segment.{}", preview_container(settings.codec)));
        let mut encode_tail = preview_encode_tail(settings, media.fps);
        encode_tail.extend(["-y".to_owned(), segment.to_string_lossy().into_owned()]);
        let mut encode = hidden_command(ffmpeg);
        encode.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &start,
            "-t",
            &length,
            "-i",
        ]);
        encode.arg(input).args(&encode_tail);
        run_command_cancellable(&mut encode, cancel, "clip encoding")?;
        check_cancelled(cancel)?;

        run_ffmpeg_cancellable(
            ffmpeg,
            ["-hide_banner", "-loglevel", "error", "-i"],
            &segment,
            &[
                "-an",
                "-vf",
                &frames,
                "-q:v",
                "1",
                "-y",
                compressed_dir
                    .join("frame_%04d.jpg")
                    .to_str()
                    .unwrap_or_default(),
            ],
            cancel,
        )?;
        let _ = fs::remove_file(&segment);

        let frame_count = count_frames(&original_dir).min(count_frames(&compressed_dir));
        if frame_count == 0 {
            return Err("FFmpeg produced no clip frames".to_owned());
        }
        Ok(VideoClip {
            request_id,
            fps,
            frame_count,
            start_seconds,
            original_dir,
            compressed_dir,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&directory);
    }
    result
}

/// A block of ORIGINAL (never encoded) frames for the in-card player: the trimmed range
/// is decoded once per window in JPEG chunks and played back from disk, which keeps
/// scrubbing, looping and instant seeks smooth without hammering FFmpeg per frame.
pub struct PlayerChunk {
    pub request_id: u64,
    /// Absolute index of the chunk's first frame in `PLAYER_FPS` numbering.
    pub first_frame: usize,
    pub frame_count: usize,
    pub fps: f64,
    pub dir: PathBuf,
    /// PCM WAV of the same window (44.1 kHz stereo s16le) for the player's sound track;
    /// `None` when the source has no audio stream.
    pub audio: Option<PathBuf>,
}

pub const PLAYER_FPS: f64 = 15.0;
pub const PLAYER_CHUNK_SECONDS: f64 = 4.0;
pub const PLAYER_AUDIO_RATE: u32 = 44100;
/// Frame widths the player chunks are decoded at: the inline card is only ~370 px
/// wide, while the full-screen window shows the picture a few times larger, so it
/// asks for a much wider decode — a 480 px frame stretched over a 1900 px window
/// is what made the full-screen player look blurry.
pub const PLAYER_INLINE_WIDTH: u32 = 480;
pub const PLAYER_FULLSCREEN_WIDTH: u32 = 1280;

/// Delete player chunk and compare clip folders that a killed or crashed instance left
/// behind in the temp dir; anything touched in the last minute may belong to a live
/// instance, so it stays. The clips and full-screen chunks are wide now, and an unclean
/// exit leaks hundreds of megabytes per open, which is real disk growth over time.
pub fn cleanup_stale_player_dirs() {
    let Ok(temp) = fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = SystemTime::now() - Duration::from_secs(60);
    for entry in temp.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("stable-video-player-") && !name.starts_with("stable-video-clip-") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|when| when < cutoff);
        if stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Decode `PLAYER_CHUNK_SECONDS` of original frames starting at `first_second` into a
/// fresh temp directory. The caller deletes the directory when it is done with the chunk.
pub fn start_player_chunk(
    request_id: u64,
    ffmpeg: PathBuf,
    input: PathBuf,
    first_second: f64,
    max_width: u32,
    cancel: Arc<AtomicBool>,
    events: Sender<Result<PlayerChunk, String>>,
) {
    thread::spawn(move || {
        let result = player_chunk(
            request_id,
            &ffmpeg,
            &input,
            first_second,
            max_width,
            &cancel,
        );
        let _ = events.send(result);
    });
}

fn player_chunk(
    request_id: u64,
    ffmpeg: &Path,
    input: &Path,
    first_second: f64,
    max_width: u32,
    cancel: &AtomicBool,
) -> Result<PlayerChunk, String> {
    check_cancelled(cancel)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("System clock error: {error}"))?
        .as_nanos();
    let directory = std::env::temp_dir().join(format!(
        "stable-video-player-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create player directory: {error}"))?;

    let result = (|| {
        let first_second = first_second.max(0.0);
        let seek = format!("{first_second:.3}");
        let length = format!("{:.3}", PLAYER_CHUNK_SECONDS);
        let frames = format!("fps={PLAYER_FPS},scale='min({max_width},iw)':-2");
        run_ffmpeg_cancellable(
            ffmpeg,
            [
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &seek,
                "-t",
                &length,
                "-i",
            ],
            input,
            &[
                "-an",
                "-vf",
                &frames,
                "-q:v",
                "3",
                "-y",
                directory
                    .join("frame_%04d.jpg")
                    .to_str()
                    .unwrap_or_default(),
            ],
            cancel,
        )?;
        let frame_count = count_frames(&directory);
        if frame_count == 0 {
            return Err("FFmpeg produced no player frames".to_owned());
        }
        // Same window as PCM WAV for playback sound. A source without an audio stream
        // simply fails this pass — the chunk then plays silently, which is not an error.
        let audio = directory.join("audio.wav");
        let audio_ok = run_ffmpeg_cancellable(
            ffmpeg,
            [
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &seek,
                "-t",
                &length,
                "-i",
            ],
            input,
            &[
                "-vn",
                "-ac",
                "2",
                "-ar",
                &PLAYER_AUDIO_RATE.to_string(),
                "-c:a",
                "pcm_s16le",
                "-y",
                audio.to_str().unwrap_or_default(),
            ],
            cancel,
        )
        .is_ok()
            && audio.exists();
        Ok(PlayerChunk {
            request_id,
            first_frame: (first_second * PLAYER_FPS).round() as usize,
            frame_count,
            fps: PLAYER_FPS,
            dir: directory.clone(),
            audio: audio_ok.then_some(audio),
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&directory);
    }
    result
}

fn count_frames(directory: &Path) -> usize {
    fs::read_dir(directory)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "jpg")
                })
                .count()
        })
        .unwrap_or(0)
}

pub fn preview_timestamp(duration_us: f64, position: f32) -> f64 {
    let duration = (duration_us / 1_000_000.0).max(0.0);
    let latest_frame = (duration - 0.05).max(0.0);
    (duration * f64::from(position.clamp(0.0, 1.0))).min(latest_frame)
}

/// Error marker for a preview the user stopped with the «Стоп рендер» button.
pub const PREVIEW_CANCELLED: &str = "preview-cancelled";

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err(PREVIEW_CANCELLED.to_owned())
    } else {
        Ok(())
    }
}

/// Same as `Command::output` but polls the cancel flag and kills FFmpeg when it flips,
/// so stopping a render frees the encoder immediately instead of waiting for the encode.
fn run_command_cancellable(
    command: &mut Command,
    cancel: &AtomicBool,
    label: &str,
) -> Result<(), String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not start {label}: {error}"))?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PREVIEW_CANCELLED.to_owned());
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(40)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Could not run {label}: {error}"));
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("Could not finish {label}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "FFmpeg {label} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn run_ffmpeg_cancellable<const N: usize>(
    ffmpeg: &Path,
    head: [&str; N],
    input: &Path,
    tail: &[&str],
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut command = hidden_command(ffmpeg);
    command.args(head).arg(input).args(tail);
    run_command_cancellable(&mut command, cancel, "preview")
}

fn load_preview_image(path: &Path) -> Result<PreviewImage, String> {
    let image = image::open(path)
        .map_err(|error| format!("Could not load preview image: {error}"))?
        .into_rgba8();
    let (width, height) = image.dimensions();
    Ok(PreviewImage {
        width: width as usize,
        height: height as usize,
        rgba: image.into_raw(),
    })
}

fn hidden_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[cfg(target_os = "windows")]
fn set_process_suspended(process_id: u32, suspend: bool) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            Threading::{OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME},
        },
    };

    // SAFETY: the snapshot handle is validated, THREADENTRY32 has the required size,
    // and every opened Windows handle is closed before returning.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(format!(
                "Could not inspect FFmpeg threads: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = Thread32First(snapshot, &mut entry) != 0;
        let mut changed = 0_u32;
        while found {
            if entry.th32OwnerProcessID == process_id {
                let thread_handle = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread_handle.is_null() {
                    let result = if suspend {
                        SuspendThread(thread_handle)
                    } else {
                        ResumeThread(thread_handle)
                    };
                    if result != u32::MAX {
                        changed += 1;
                    }
                    CloseHandle(thread_handle);
                }
            }
            found = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);

        if changed == 0 {
            Err("Could not change FFmpeg pause state".to_owned())
        } else {
            Ok(())
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn set_process_suspended(_process_id: u32, _suspend: bool) -> Result<(), String> {
    Err("Pause is supported only on Windows".to_owned())
}

#[cfg(target_os = "windows")]
fn terminate_process(process_id: u32) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
    };

    // SAFETY: OpenProcess returns a validated handle for this FFmpeg PID, which is
    // used only for termination and closed immediately afterwards.
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, 0, process_id);
        if process.is_null() {
            return Err(format!(
                "Could not open FFmpeg for stopping: {}",
                std::io::Error::last_os_error()
            ));
        }
        let terminated = TerminateProcess(process, 1) != 0;
        CloseHandle(process);
        if terminated {
            Ok(())
        } else {
            Err(format!(
                "Could not stop FFmpeg: {}",
                std::io::Error::last_os_error()
            ))
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn terminate_process(_process_id: u32) -> Result<(), String> {
    Err("Stop is supported only on Windows".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn trim_bounds_the_encode_to_the_kept_section() {
        let settings = EncodeSettings::default();
        let args = ffmpeg_args_trimmed(
            Path::new("input.mp4"),
            Path::new("output.mp4"),
            &settings,
            30.0,
            None,
            Some((12.5, 40.0)),
        );
        let input_at = args.iter().position(|arg| arg == "-i").unwrap();
        let seek_at = args.iter().position(|arg| arg == "-ss").unwrap();
        let len_at = args.iter().position(|arg| arg == "-t").unwrap();
        // `-ss` is an input option (it precedes `-i`, like `-hwaccel`); `-t` then counts
        // from the seek point on the output side, so exactly the trimmed length is encoded.
        assert!(seek_at < input_at, "-ss must precede -i");
        assert!(len_at > input_at, "-t must be an output option");
        assert_eq!(args[seek_at + 1], "12.500");
        assert_eq!(args[len_at + 1], "27.500");
        // No trim — neither flag appears at all.
        let plain = ffmpeg_args_trimmed(
            Path::new("input.mp4"),
            Path::new("output.mp4"),
            &settings,
            30.0,
            None,
            None,
        );
        assert!(!plain.iter().any(|arg| arg == "-ss" || arg == "-t"));
    }

    #[test]
    fn probe_windows_spread_across_a_long_file() {
        // A 3 h recording with the app's SVT-AV1 (fast) recipe: 4 windows, 12 s sampled
        // in total, each fully inside the file, spread over its whole length.
        let windows = probe_windows(11_321.91, VideoCodec::Av1);
        assert_eq!(windows.len(), 4);
        let sampled: f64 = windows.iter().map(|(_, len)| len).sum();
        assert!((sampled - 12.0).abs() < 1e-9);
        for (start, len) in &windows {
            assert!(*start >= 0.0 && *start + *len <= 11_321.91 + 1e-9);
        }
        assert!(windows[0].0 < 11_321.91 * 0.3);
        assert!(windows[3].0 > 11_321.91 * 0.6);
        // Slow software encoders get half the budget but the same coverage.
        let slow = probe_windows(11_321.91, VideoCodec::Vp9);
        assert_eq!(slow.len(), 4);
        let slow_sampled: f64 = slow.iter().map(|(_, len)| len).sum();
        assert!((slow_sampled - 6.0).abs() < 1e-9);
    }

    #[test]
    fn probe_windows_stay_proportionate_for_short_files() {
        // Short files keep the old cheap probe; nothing samples more than half the file.
        let tiny = probe_windows(1.5, VideoCodec::H264);
        assert_eq!(tiny.len(), 1);
        assert!((tiny[0].0 - 0.0).abs() < 1e-9);
        assert!((tiny[0].1 - 1.5).abs() < 1e-9);
        let short = probe_windows(30.0, VideoCodec::H264);
        assert_eq!(short.len(), 3);
        let sampled: f64 = short.iter().map(|(_, len)| len).sum();
        assert!((sampled - 12.0).abs() < 1e-9);
        for (start, len) in &short {
            assert!(*start >= 0.0 && *start + *len <= 30.0 + 1e-9);
        }
    }

    #[test]
    fn rerunning_a_task_rewrites_its_own_previous_output() {
        let dir = std::env::temp_dir().join(format!(
            "stable-video-rerun-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let input = dir.join("video.mp4");
        fs::write(&input, b"i").unwrap();
        let settings = EncodeSettings::default();
        let first = output_path(&input, &settings).unwrap();
        fs::write(&first, b"old").unwrap();
        // Re-run with the row's earlier output passed as the hint: the same name
        // comes back and ffmpeg's -y rewrites it, no «-2» clone.
        assert_eq!(
            output_path_with_previous(&input, &settings, Some(&first)).unwrap(),
            first
        );
        // Without the hint the name is taken and the free-name search still kicks
        // in — another task's result is never clobbered.
        assert_ne!(output_path(&input, &settings).unwrap(), first);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn builds_original_compatible_codec_arguments() {
        let settings = EncodeSettings {
            resolution: Resolution::P720,
            ..EncodeSettings::default()
        };
        let args = ffmpeg_args(
            Path::new("input.mov"),
            Path::new("output.mp4"),
            &settings,
            30.0,
            None,
        );
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx264"]));
        assert!(args.windows(2).any(|pair| pair == ["-crf", "24"]));
        assert!(args.windows(2).any(|pair| pair == ["-s", "1280x720"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "aac"]));
        assert_eq!(args.last().map(String::as_str), Some("output.mp4"));
    }

    #[test]
    fn applies_rate_mode_and_encoder_choices() {
        let mut settings = EncodeSettings {
            codec: VideoCodec::H265,
            rate_mode: RateMode::Cbr,
            quality: 4_000,
            hwaccel: HwAccel::Nvenc,
            audio_codec: AudioCodec::Opus,
            audio_bitrate: 128,
            gop_seconds: 2,
            ..EncodeSettings::default()
        };
        let args = ffmpeg_args(
            Path::new("input.mkv"),
            Path::new("output.mkv"),
            &settings,
            25.0,
            None,
        );
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "hevc_nvenc"]));
        assert!(args.windows(2).any(|pair| pair == ["-b:v", "4000k"]));
        assert!(args.windows(2).any(|pair| pair == ["-rc", "cbr"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "libopus"]));
        assert!(args.windows(2).any(|pair| pair == ["-b:a", "128k"]));
        assert!(args.windows(2).any(|pair| pair == ["-g", "50"]));
        // `-hwaccel` is an input option: it must precede `-i` or FFmpeg aborts with code -22.
        let hwaccel = args
            .iter()
            .position(|arg| arg == "-hwaccel")
            .expect("hwaccel should be set");
        let input_at = args
            .iter()
            .position(|arg| arg == "-i")
            .expect("input marker");
        assert_eq!(args[hwaccel + 1], "cuda");
        assert!(hwaccel < input_at);

        settings.audio_enabled = false;
        settings.extra_keys = vec!["-sn".to_owned()];
        let args = ffmpeg_args(
            Path::new("input.mkv"),
            Path::new("output.mkv"),
            &settings,
            25.0,
            None,
        );
        assert!(args.iter().any(|arg| arg == "-an"));
        assert!(!args.iter().any(|arg| arg == "-c:a"));
        assert!(args.iter().any(|arg| arg == "-sn"));
    }

    #[test]
    fn preview_uses_the_same_encoder_as_compression() {
        let settings = EncodeSettings {
            codec: VideoCodec::Av1,
            hwaccel: HwAccel::Nvenc,
            quality: 17,
            resolution: Resolution::P720,
            fps: 30,
            gop_seconds: 2,
            extra_keys: vec!["-b:v 4M".to_owned()],
            ..EncodeSettings::default()
        };
        let tail = preview_encode_tail(&settings, 50.0);
        assert!(tail.windows(2).any(|pair| pair == ["-c:v", "av1_nvenc"]));
        assert!(tail.windows(2).any(|pair| pair == ["-rc", "constqp"]));
        assert!(tail.windows(2).any(|pair| pair == ["-cq", "17"]));
        assert!(tail.windows(2).any(|pair| pair == ["-s", "1280x720"]));
        assert!(tail.windows(2).any(|pair| pair == ["-r", "30"]));
        assert!(tail.windows(2).any(|pair| pair == ["-g", "100"]));
        assert!(tail.iter().any(|arg| arg == "-b:v"));
    }

    #[test]
    fn still_preview_keeps_the_selected_svt_speed_and_vq_tuning() {
        let mut settings = tier_settings(VideoCodec::Av1, QualityTier::Normal);
        settings.speed_class = EncoderSpeed::S0;
        let tail = preview_encode_tail(&settings, 50.0);
        let preset = tail
            .iter()
            .rposition(|arg| arg == "-preset")
            .expect("selected SVT preset must be present");
        assert_eq!(tail[preset + 1], "0");
        assert!(
            tail.windows(2)
                .any(|pair| pair == ["-svtav1-params", "tune=0:enable-tf=0"])
        );
    }

    #[test]
    fn chooses_a_non_destructive_output_name() {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("stable-video-compressor-{id}"));
        fs::create_dir(&directory).expect("test directory should be created");
        let input = directory.join("holiday.mov");
        let first = directory.join("compressed-holiday.mp4");
        fs::write(&input, []).expect("test input should be created");
        fs::write(&first, []).expect("first output should be reserved");

        assert_eq!(
            output_path(&input, &EncodeSettings::default()).expect("a free name should exist"),
            directory.join("compressed-holiday-2.mp4")
        );

        fs::remove_dir_all(&directory).expect("test directory should be removed");
    }

    #[test]
    fn empty_affix_in_the_source_folder_gets_the_compress_prefix() {
        let input = Path::new("C:/videos/holiday.mp4");
        let settings = EncodeSettings {
            name_prefix: String::new(),
            ..EncodeSettings::default()
        };
        // Never the source file itself: FFmpeg would truncate it on open.
        assert_eq!(
            output_path(input, &settings).expect("a free name should exist"),
            Path::new("C:/videos/compress-holiday.mp4")
        );

        // Postfix mode with an empty affix still lands on «compress-…».
        let postfix = EncodeSettings {
            name_prefix: String::new(),
            name_is_postfix: true,
            ..EncodeSettings::default()
        };
        assert_eq!(
            output_path(input, &postfix).expect("a free name should exist"),
            Path::new("C:/videos/compress-holiday.mp4")
        );

        // An explicit affix keeps working untouched.
        let explicit = EncodeSettings {
            name_prefix: "compres".to_owned(),
            ..EncodeSettings::default()
        };
        assert_eq!(
            output_path(input, &explicit).expect("a free name should exist"),
            Path::new("C:/videos/compres-holiday.mp4")
        );
    }

    #[test]
    fn rebuilds_loudnorm_filter_from_measured_json() {
        let json = "{\n  \"input_i\" : \"-23.407230\",\n  \"input_tp\" : \"-1.719465\",\n  \"input_lra\" : \"5.100000\",\n  \"input_thresh\" : \"-33.407230\",\n  \"target_thresh\" : \"-33.8\"\n}";
        let filter = parse_loudnorm_json(json).expect("the filter should be rebuilt");
        assert!(filter.starts_with("loudnorm=I=-16"));
        assert!(filter.contains("measured_I=-23.407230"));
        assert!(filter.contains("measured_TP=-1.719465"));
        assert!(filter.contains("measured_LRA=5.100000"));
        assert!(filter.contains("measured_thresh=-33.407230"));
    }

    #[test]
    fn maps_timeline_position_without_seeking_past_the_last_frame() {
        assert_eq!(preview_timestamp(10_000_000.0, 0.25), 2.5);
        assert_eq!(preview_timestamp(10_000_000.0, 1.0), 9.95);
        assert_eq!(preview_timestamp(10_000_000.0, -1.0), 0.0);
    }

    #[test]
    fn parses_video_duration_and_frame_rate() {
        let stderr = "Duration: 00:01:02.50, start: 0.000000\nStream #0:0: Video: h264, yuv420p, 1920x1080, 29.97 fps, 30 tbr";
        assert_eq!(parse_duration_us(stderr), Some(62_500_000.0));
        assert_eq!(parse_fps(stderr), Some(29.97));
        assert_eq!(parse_rate("30000/1001"), Some(30000.0 / 1001.0));
    }

    #[test]
    fn parses_resolution_and_audio_rate() {
        let stderr = "Input #0, mov,mp4 from 'clip.mp4':\n  Duration: 00:00:54.00\n  Stream #0:0: Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv), 1920x1080 [SAR 1:1 DAR 16:9], 24 fps\n  Stream #0:1: Audio: aac (LC), 48000 Hz, stereo, fltp, 128 kb/s";
        assert_eq!(parse_resolution(stderr), Some((1920, 1080)));
        assert_eq!(parse_audio_hz(stderr), Some(48_000));

        let silent = "Stream #0:0: Video: vp9, 1280x720, 30 fps";
        assert_eq!(parse_resolution(silent), Some((1280, 720)));
        assert_eq!(parse_audio_hz(silent), None);
    }

    #[test]
    fn software_codec_under_a_vendor_toggle_keeps_the_software_recipe() {
        // libaom-av1 and libvpx-vp9 have no NVENC variant; the vendor `-rc`/`-cq` flags
        // would abort the encode, so CRF must survive the global hardware toggle.
        for codec in [VideoCodec::Av1Aom, VideoCodec::Vp9] {
            let settings = EncodeSettings {
                codec,
                rate_mode: RateMode::Crf,
                quality: 30,
                hwaccel: HwAccel::Nvenc,
                ..EncodeSettings::default()
            };
            let args = ffmpeg_args(
                Path::new("input.mkv"),
                Path::new("output.mkv"),
                &settings,
                30.0,
                None,
            );
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["-c:v", codec.ffmpeg_name()])
            );
            assert!(args.windows(2).any(|pair| pair == ["-crf", "30"]));
            assert!(
                !args
                    .iter()
                    .any(|arg| arg == "-rc" || arg == "-cq" || arg == "-qp_min")
            );
        }
    }

    #[test]
    fn software_encoders_get_safe_defaults_that_extra_keys_can_override() {
        let args_for = |codec: VideoCodec, extra: &str| {
            let settings = EncodeSettings {
                codec,
                extra_keys: vec![extra.to_owned()],
                ..EncodeSettings::default()
            };
            ffmpeg_args(
                Path::new("input.mkv"),
                Path::new("output.mkv"),
                &settings,
                30.0,
                None,
            )
        };
        // VP9 ignores `-crf` unless the bitrate target is 0.
        let vp9 = args_for(VideoCodec::Vp9, "");
        assert!(vp9.windows(2).any(|pair| pair == ["-b:v", "0"]));
        // SVT-AV1 on the FFmpeg default preset is a bad quality trade-off.
        let svt = args_for(VideoCodec::Av1, "");
        assert!(svt.windows(2).any(|pair| pair == ["-preset", "6"]));
        // libaom without row-mt runs single-threaded per frame.
        let aom = args_for(VideoCodec::Av1Aom, "");
        assert!(aom.windows(2).any(|pair| pair == ["-row-mt", "1"]));
        // Extra keys are appended after the recipe, so the user's value wins.
        let tuned = args_for(VideoCodec::Vp9, "-b:v 2M");
        let last = tuned
            .iter()
            .rposition(|arg| arg == "-b:v")
            .expect("bitrate option");
        assert_eq!(tuned[last + 1], "2M");
    }

    #[test]
    fn built_in_tier_presets_tighten_per_codec_scale() {
        let presets = built_in_presets();
        assert_eq!(
            presets.len(),
            VideoCodec::ALL
                .iter()
                .map(|codec| codec.tiers().len())
                .sum::<usize>()
        );
        let mut names: Vec<&str> = presets.iter().map(|(name, _)| name.as_str()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), presets.len());
        for codec in VideoCodec::ALL {
            let low = tier_settings(codec, QualityTier::Low).quality;
            let normal = tier_settings(codec, QualityTier::Normal).quality;
            let master = tier_settings(codec, QualityTier::Master);
            assert!(master.quality <= codec.quality_max());
            assert!(low <= codec.quality_max());
            let args = ffmpeg_args(
                Path::new("input.mkv"),
                Path::new("output.mkv"),
                &master,
                30.0,
                None,
            );
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["-c:v", codec.ffmpeg_name()])
            );
            if let Some((min, max)) = codec.profile_range() {
                // All-intra editing codecs: the profile index is the quality scale,
                // bigger = better, and the tier must land inside the legal range.
                assert!(
                    low < normal && normal < master.quality,
                    "profile tiers must improve toward Мастер on the {codec:?} scale"
                );
                assert!(low >= min && master.quality <= max);
                assert_eq!(master.container, Container::Mov);
                let profile = master.quality.to_string();
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["-profile:v", profile.as_str()])
                );
                assert!(!args.iter().any(|arg| arg == "-crf"));
                match codec {
                    // DNxHR needs the pixel format the profile demands, ProRes negotiates.
                    VideoCodec::Dnxhr => {
                        let pixels = if master.quality >= 4 {
                            "yuv422p10le"
                        } else {
                            "yuv422p"
                        };
                        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", pixels]));
                    }
                    _ => assert!(!args.iter().any(|arg| arg == "-pix_fmt")),
                }
                continue;
            }
            assert!(
                low > normal && normal > master.quality,
                "CRF tiers must tighten toward Мастер on the {codec:?} scale"
            );
            // Editing tier: 10-bit for smooth gradients, software encoder so the
            // researched CRF numbers stay valid.
            assert_eq!(master.pixel_format, PixelFormat::Yuv420P10);
            assert_eq!(master.hwaccel, HwAccel::Off);
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["-pix_fmt", "yuv420p10le"])
            );
        }
        let vp9 = tier_settings(VideoCodec::Vp9, QualityTier::Master);
        assert_eq!(vp9.container, Container::Webm);
        let args = ffmpeg_args(
            Path::new("input.mkv"),
            Path::new("output.webm"),
            &vp9,
            30.0,
            None,
        );
        assert!(args.windows(2).any(|pair| pair == ["-b:v", "0"]));
    }

    #[test]
    fn webm_recipes_never_mux_aac_or_mp3() {
        // WebM refuses AAC/MP3 when writing the header: the encode, the size probe and
        // the compare preview would all fail, and the UI would sit on stale numbers and
        // stale frames. The recipe maps the audio codec to what the container accepts.
        let audio_for = |container: Container, audio: AudioCodec| {
            let settings = EncodeSettings {
                container,
                audio_codec: audio,
                ..EncodeSettings::default()
            };
            ffmpeg_args(
                Path::new("input.mkv"),
                Path::new("output.out"),
                &settings,
                30.0,
                None,
            )
        };
        for audio in [AudioCodec::Aac, AudioCodec::Mp3] {
            let args = audio_for(Container::Webm, audio);
            assert!(args.windows(2).any(|pair| pair == ["-c:a", "libopus"]));
            assert!(
                !args
                    .windows(2)
                    .any(|pair| pair[0] == "-c:a" && pair[1] != "libopus"),
                "WebM must not carry {audio:?}"
            );
        }
        // An explicit copy request is the user's own risk, not silently rewritten.
        let copied = audio_for(Container::Webm, AudioCodec::Copy);
        assert!(copied.windows(2).any(|pair| pair == ["-c:a", "copy"]));
        let mp4 = audio_for(Container::Mp4, AudioCodec::Aac);
        assert!(mp4.windows(2).any(|pair| pair == ["-c:a", "aac"]));
    }

    #[test]
    fn built_in_vp9_presets_carry_webm_legal_audio() {
        for tier in QualityTier::ALL {
            let vp9 = tier_settings(VideoCodec::Vp9, tier);
            assert_eq!(vp9.container, Container::Webm);
            assert_eq!(vp9.audio_codec, AudioCodec::Opus);
        }
        for codec in [
            VideoCodec::H264,
            VideoCodec::H265,
            VideoCodec::Av1,
            VideoCodec::Av1Aom,
        ] {
            assert_eq!(
                tier_settings(codec, QualityTier::Low).audio_codec,
                AudioCodec::Aac
            );
        }
    }

    #[test]
    fn built_in_editing_codec_presets_ship_with_legal_profiles() {
        // ProRes and DNxHR presets must exist for every tier, mux to MOV and carry
        // `-profile:v` instead of rate-control flags.
        let presets = built_in_presets();
        for codec in [VideoCodec::ProRes, VideoCodec::Dnxhr] {
            for tier in codec.tiers() {
                let name = tier_preset_name(codec, *tier);
                assert!(
                    presets.iter().any(|(n, _)| *n == name),
                    "preset {name} must ship"
                );
            }
            // A proxy-grade Low tier defeats the purpose of an editing intermediate.
            let low = tier_preset_name(codec, QualityTier::Low);
            assert!(
                !presets.iter().any(|(n, _)| *n == low),
                "preset {low} must not ship for {codec:?}"
            );
            let master = tier_settings(codec, QualityTier::Master);
            assert_eq!(master.container, Container::Mov);
            assert_eq!(master.audio_codec, AudioCodec::Aac);
            let args = ffmpeg_args(
                Path::new("input.mkv"),
                Path::new("output.mov"),
                &master,
                30.0,
                None,
            );
            let profile = master.quality.to_string();
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["-profile:v", profile.as_str()])
            );
            assert!(!args.iter().any(|arg| arg == "-crf"));
        }
        // Legacy DNxHD (profile 0) only accepts a handful of exact frame sizes, so an
        // out-of-range custom value clamps into the DNxHR range instead of failing.
        let mut legacy = tier_settings(VideoCodec::Dnxhr, QualityTier::Low);
        legacy.quality = 0;
        let args = ffmpeg_args(
            Path::new("input.mkv"),
            Path::new("output.mov"),
            &legacy,
            30.0,
            None,
        );
        assert!(args.windows(2).any(|pair| pair == ["-profile:v", "1"]));
    }

    #[test]
    fn speed_class_choice_outranks_every_other_speed_knob() {
        // The explicit UI choice takes over the knob: the tier's own speed key is
        // dropped as a duplicate and the selector's value is the one that runs.
        let mut svt = tier_settings(VideoCodec::Av1, QualityTier::Normal);
        svt.speed_class = EncoderSpeed::S2;
        let args = ffmpeg_args(Path::new("in.mkv"), Path::new("out.mkv"), &svt, 30.0, None);
        let last = args
            .iter()
            .rposition(|arg| arg == "-preset")
            .expect("SVT must get a preset");
        assert_eq!(args[last + 1], "2"); // replaces the tier's selected preset 6
        assert_eq!(args.iter().filter(|arg| *arg == "-preset").count(), 1); // key dropped as duplicate

        let mut vp9 = tier_settings(VideoCodec::Vp9, QualityTier::Normal);
        vp9.speed_class = EncoderSpeed::S10; // above the libvpx ceiling
        let args = ffmpeg_args(Path::new("in.mkv"), Path::new("out.webm"), &vp9, 30.0, None);
        let last = args
            .iter()
            .rposition(|arg| arg == "-cpu-used")
            .expect("VP9 must get a cpu class");
        assert_eq!(args[last + 1], "8"); // clamped, beats the tier's cpu-used 3
        assert_eq!(args.iter().filter(|arg| *arg == "-cpu-used").count(), 1); // key dropped as duplicate
        assert!(args.windows(2).any(|pair| pair == ["-b:v", "0"]));
    }

    #[test]
    fn auto_speed_class_changes_nothing_and_hardware_skips_the_knob() {
        let svt = tier_settings(VideoCodec::Av1, QualityTier::Normal);
        let args = ffmpeg_args(Path::new("in.mkv"), Path::new("out.mkv"), &svt, 30.0, None);
        let last = args
            .iter()
            .rposition(|arg| arg == "-preset")
            .expect("the preset value must be present");
        assert_eq!(args[last + 1], "6");

        // A hardware AV1 encoder has no software preset to append.
        let mut hw = EncodeSettings {
            codec: VideoCodec::Av1,
            hwaccel: HwAccel::Nvenc,
            speed_class: EncoderSpeed::S2,
            ..EncodeSettings::default()
        };
        let args = ffmpeg_args(Path::new("in.mkv"), Path::new("out.mkv"), &hw, 30.0, None);
        assert!(!args.iter().any(|arg| arg == "-preset"));
        // The selector also stays out of the way when the tier's own key is present:
        // it simply does not append, so the last occurrence is the tier's.
        hw.extra_keys = vec!["-preset 8".to_owned()];
        let args = ffmpeg_args(Path::new("in.mkv"), Path::new("out.mkv"), &hw, 30.0, None);
        let last = args
            .iter()
            .rposition(|arg| arg == "-preset")
            .expect("extra key must survive");
        assert_eq!(args[last + 1], "8");
    }

    #[test]
    fn an_old_single_extra_key_config_folds_into_the_key_list() {
        let old: EncodeSettings = serde_json::from_str(
            r#"{"codec": "Vp9", "quality": 30, "extra_key": "-cpu-used 3 -row-mt 1"}"#,
        )
        .expect("configs saved before the key list must keep loading");
        assert_eq!(old.extra_keys, vec!["-cpu-used 3 -row-mt 1"]);
        let empty: EncodeSettings = serde_json::from_str(r#"{"extra_key": ""}"#)
            .expect("an empty legacy key is just no key");
        assert!(empty.extra_keys.is_empty());
        let new: EncodeSettings = serde_json::from_str(
            r#"{"codec": "Vp9", "quality": 30, "extra_keys": ["-sn", "-level 4.1"]}"#,
        )
        .expect("the key list form must load");
        assert_eq!(new.extra_keys, ["-sn".to_owned(), "-level 4.1".to_owned()]);
    }

    #[test]
    fn several_keys_land_and_duplicates_of_ui_options_are_dropped() {
        let mut settings = EncodeSettings {
            codec: VideoCodec::Vp9,
            extra_keys: vec![
                "-sn".to_owned(),
                "-tune grain".to_owned(),
                // The faststart and strip-metadata checkboxes already emit these two;
                // checking the same key again must not put the flag in twice.
                "-movflags +faststart".to_owned(),
                "-map_metadata -1".to_owned(),
            ],
            ..EncodeSettings::default()
        };
        let args = ffmpeg_args(
            Path::new("in.mkv"),
            Path::new("out.mp4"),
            &settings,
            30.0,
            None,
        );
        let count = |args: &[String], flag: &str| args.iter().filter(|arg| arg == &flag).count();
        assert!(args.windows(2).any(|pair| pair == ["-tune", "grain"]));
        assert_eq!(count(&args, "-sn"), 1);
        assert_eq!(count(&args, "-movflags"), 1);
        assert_eq!(count(&args, "-map_metadata"), 1);

        // A muted soundtrack already means `-an`: the checked key stays out of the way.
        settings.audio_enabled = false;
        settings.extra_keys = vec!["-an".to_owned()];
        let args = ffmpeg_args(
            Path::new("in.mkv"),
            Path::new("out.mp4"),
            &settings,
            30.0,
            None,
        );
        assert_eq!(count(&args, "-an"), 1);

        // WebM has no faststart from the checkbox, so there the key is the only source
        // and it must survive rather than be eaten as a duplicate.
        settings.container = Container::Webm;
        settings.audio_enabled = true;
        settings.extra_keys = vec!["-movflags +faststart".to_owned()];
        let args = ffmpeg_args(
            Path::new("in.mkv"),
            Path::new("out.webm"),
            &settings,
            30.0,
            None,
        );
        assert_eq!(count(&args, "-movflags"), 1);
        // And the speed class still outranks a checked speed key: one knob, the UI's.
        let mut svt = tier_settings(VideoCodec::Av1, QualityTier::Normal);
        svt.speed_class = EncoderSpeed::S4;
        svt.extra_keys = vec!["-preset 8".to_owned()];
        let args = ffmpeg_args(Path::new("in.mkv"), Path::new("out.mkv"), &svt, 30.0, None);
        assert_eq!(count(&args, "-preset"), 1);
        let last = args
            .iter()
            .rposition(|arg| arg == "-preset")
            .expect("the selector's preset must be there");
        assert_eq!(args[last + 1], "4");
    }

    #[test]
    fn an_audio_mapping_key_replaces_the_default_audio_map() {
        let count = |args: &[String], flag: &str| args.iter().filter(|arg| arg == &flag).count();
        let specs_after_map = |args: &[String]| -> Vec<String> {
            args.windows(2)
                .filter(|pair| pair[0] == "-map")
                .map(|pair| pair[1].clone())
                .collect()
        };

        // Without the key the default first-track map stands, untouched.
        let settings = EncodeSettings::default();
        let args = ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &settings,
            30.0,
            None,
        );
        assert_eq!(specs_after_map(&args), ["0:v:0", "0:a:0?"]);

        // The «all audio tracks» key takes the mapping over entirely. Keeping the
        // default map next to it is what duplicated every audio stream: one extra
        // identical track on a single-track file, a copy of each on a multi-track one.
        let one_track = EncodeSettings {
            extra_keys: vec!["-map 0:a".to_owned()],
            ..EncodeSettings::default()
        };
        let args = ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &one_track,
            30.0,
            None,
        );
        assert_eq!(specs_after_map(&args), ["0:v:0", "0:a?"]);
        assert_eq!(count(&args, "-map"), 2);

        // Multi-track audio gets the same treatment: the key alone maps, so no track
        // is written twice.
        let multi = EncodeSettings {
            multi_audio: true,
            extra_keys: vec!["-map 0:a".to_owned()],
            ..EncodeSettings::default()
        };
        let args = ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &multi,
            30.0,
            None,
        );
        assert_eq!(specs_after_map(&args), ["0:v:0", "0:a?"]);
        assert_eq!(count(&args, "-map"), 2);

        // A bare audio map is made optional, so a video with no audio at all still
        // encodes instead of aborting on a map that matches nothing.
        let mut silent = one_track.clone();
        silent.extra_keys = vec!["-map 0:a:1".to_owned()];
        let args = ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &silent,
            30.0,
            None,
        );
        assert_eq!(specs_after_map(&args), ["0:v:0", "0:a:1?"]);

        // Video maps and a disabled soundtrack are left alone: `-an` still wins.
        let mut only_video = one_track.clone();
        only_video.extra_keys = vec!["-map 0:v".to_owned()];
        let args = ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &only_video,
            30.0,
            None,
        );
        assert_eq!(count(&args, "0:a:0?"), 1);

        only_video.audio_enabled = false;
        only_video.extra_keys = vec!["-map 0:a".to_owned()];
        let args = ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &only_video,
            30.0,
            None,
        );
        assert_eq!(count(&args, "-an"), 1);
        assert_eq!(count(&args, "-map"), 2);
    }

    #[test]
    fn preview_tail_maps_video_when_a_key_brings_its_own_map() {
        // The compare preview carries no map of its own; an extra audio-map key must
        // not knock out the auto-selected video stream (the muxer would see nothing).
        let settings = EncodeSettings {
            extra_keys: vec!["-map 0:a".to_owned()],
            ..EncodeSettings::default()
        };
        let tail = preview_encode_tail(&settings, 50.0);
        assert!(tail.windows(2).any(|pair| pair == ["-map", "0:v:0?"]));
        assert!(tail.windows(2).any(|pair| pair == ["-map", "0:a?"]));
        assert!(tail.iter().any(|arg| arg == "-an"));
    }
}
