use crate::compressor::{
    self, AudioCodec, Container, EncodeSettings, EncoderSpeed, FileProbe, HwAccel, LoudnormMode,
    PixelFormat, RateMode, Resolution, VideoClip, VideoCodec, WorkerCommand, WorkerEvent,
};
use eframe::egui::{
    self, Align, Color32, FontId, Frame, Layout, Margin, Pos2, Rect, RichText, Stroke,
    TextureHandle, Vec2,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

// Minimum inner window size in logical points. The controls column (410) plus the tabs and
// the compare card (min width 560 + padding) need ~1116, and the preview block (min height
// 220) plus its header and transport row need ~540. Shrinking past this would clip the
// preview on the right and at the bottom, so resizing must stop at the preview edges.
pub const MIN_INNER_SIZE: [f32; 2] = [560.0, 360.0];
const EDITOR_MIN_WIDTH: f32 = 1100.0;

const BG: Color32 = Color32::from_rgb(10, 16, 28);
const CARD: Color32 = Color32::from_rgb(18, 27, 43);
const CARD_HOVER: Color32 = Color32::from_rgb(23, 34, 53);
const TEXT: Color32 = Color32::from_rgb(236, 242, 249);
const MUTED: Color32 = Color32::from_rgb(143, 157, 177);
const ACCENT: Color32 = Color32::from_rgb(67, 211, 179);
const ACCENT_DARK: Color32 = Color32::from_rgb(30, 160, 137);
const DANGER: Color32 = Color32::from_rgb(255, 108, 125);
// Border of the tickbox on a row whose file has already been converted.
const DONE_BLUE: Color32 = Color32::from_rgb(96, 165, 250);
// Trim handles on the player's transport bar.
const TRIM_ORANGE: Color32 = Color32::from_rgb(255, 152, 0);

type ClipImages = (Option<egui::ColorImage>, Option<egui::ColorImage>);
type ClipDecode = (usize, Receiver<ClipImages>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Language {
    #[default]
    Ru,
    En,
}

/// Curated extra FFmpeg arguments for the Advanced tab: key, RU and EN description.
const FFMPEG_KEYS: [(&str, &str, &str); 15] = [
    (
        "-movflags +faststart",
        "Быстрый старт воспроизведения в сети",
        "Faster web playback start",
    ),
    (
        "-sn",
        "Убрать субтитры из результата",
        "Remove subtitle streams",
    ),
    (
        "-map_metadata -1",
        "Полностью очистить метаданные",
        "Strip all metadata",
    ),
    (
        "-map_chapters -1",
        "Удалить главы из результата",
        "Drop chapters",
    ),
    (
        "-map 0:a",
        "Добавить все аудиодорожки",
        "Keep every audio track",
    ),
    ("-an", "Убрать всё аудио", "Remove all audio"),
    (
        "-tune grain",
        "Беречь зерно плёнки при сжатии",
        "Preserve film grain",
    ),
    (
        "-tune fastdecode",
        "Легче декодируется на слабых устройствах",
        "Easier decoding on weak devices",
    ),
    (
        "-svtav1-params tune=0:enable-tf=0",
        "SVT-AV1: сохранить фактуру и мелкие детали",
        "SVT-AV1: preserve texture and fine detail",
    ),
    (
        "-profile:v high10",
        "10-битный профиль H.264",
        "10-bit H.264 profile",
    ),
    (
        "-level 4.1",
        "Ограничить уровень кодека для совместимости",
        "Cap the codec level for compatibility",
    ),
    ("-bf 0", "Отключить B-кадры", "Disable B-frames"),
    ("-vf hqdn3d", "Лёгкое шумоподавление", "Light denoising"),
    (
        "-vf unsharp",
        "Лёгкое повышение резкости",
        "Light sharpening",
    ),
    (
        "-max_muxing_queue_size 4096",
        "Запас памяти при сборке файла",
        "More muxing headroom",
    ),
];

/// Preview source: a still frame or the short clip decoded from the video.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MediaMode {
    #[default]
    Image,
    Video,
}

/// How the original and compressed previews are arranged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CompareLayout {
    #[default]
    Slider,
    SideBySide,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SideTab {
    #[default]
    Compare,
    Advanced,
    Batch,
}

/// How far one row of the «Задачи» table has come.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum TaskStatus {
    #[default]
    NotCompressed,
    /// Done with the named preset (empty name = the left-column Custom settings).
    Compressed {
        preset: String,
    },
    InProgress,
}

/// One row of the «Задачи» table: a video queued for batch compression. Rows live
/// in the config, so the list survives restarts; `id` keeps the running queue
/// valid while rows are removed from underneath it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct TaskItem {
    #[serde(default)]
    id: u64,
    path: PathBuf,
    /// Tickbox state: only checked rows are converted.
    #[serde(default = "default_true")]
    checked: bool,
    #[serde(default)]
    status: TaskStatus,
    /// Output of the last successful run; None once the file is gone (deleted by hand).
    #[serde(default)]
    compressed: Option<PathBuf>,
    /// Source duration from the probe; None until the probe answers.
    #[serde(default)]
    duration_seconds: Option<f64>,
    /// Source size in bytes, refreshed on add and at start-up.
    #[serde(default)]
    size_bytes: u64,
    /// Kept section in seconds when the task was pushed from the left block with
    /// a trim applied; batch conversion cuts the video to this range.
    #[serde(default)]
    trim: Option<(f64, f64)>,
    /// Source video properties from the probe (0 until the probe answers).
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    fps: f64,
    /// «Перезаписать»: after a fully successful encode the original file is
    /// replaced by the compressed one under the original name. Opt-in per row
    /// through a confirmation dialog, never on by default.
    #[serde(default)]
    overwrite: bool,
    /// With overwrite: move the original into a «Backup» folder next to it
    /// before the replacement.
    #[serde(default)]
    overwrite_backup: bool,
    /// Preset this row will encode with: the preset chosen in the left column at
    /// the moment the task was added, changeable per row in the «Пресет» column
    /// (empty name = Custom, the left-column settings).
    #[serde(default)]
    preset: String,
}

fn default_true() -> bool {
    true
}

/// A named encoding recipe created on the Advanced tab and selectable on the left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct UserPreset {
    name: String,
    settings: EncodeSettings,
}

#[derive(Debug, Serialize, Deserialize)]
struct Config {
    #[serde(default)]
    language: Language,
    #[serde(default = "default_crf")]
    crf: u8,
    /// Resolution chosen in the left column while Custom is active.
    #[serde(default)]
    left_resolution: Resolution,
    /// Preset chosen in the left column; empty means Custom (the left controls rule).
    #[serde(default)]
    left_preset: String,
    /// Working draft edited on the Advanced tab.
    #[serde(default)]
    advanced: EncodeSettings,
    /// Name of the saved preset the draft mirrors; empty means an unsaved draft.
    #[serde(default)]
    editing_preset: String,
    #[serde(default)]
    presets: Vec<UserPreset>,
    /// The built-in per-codec tier presets have been seeded into the list once;
    /// deleting them afterwards keeps them deleted.
    #[serde(default)]
    presets_seeded: bool,
    /// Which built-in tier release was seeded. Releases that add codec presets
    /// bump PRESET_SEED_VERSION so existing configs pick the new ones up too.
    #[serde(default)]
    presets_seed_version: u32,
    /// Base order of the key checkboxes; the checked ones are pulled to the top at draw time.
    #[serde(default = "default_key_order")]
    key_order: Vec<String>,
    /// Rows of the «Задачи» tab.
    #[serde(default)]
    tasks: Vec<TaskItem>,
    /// Window geometry remembered from the last close:
    /// [outer x, outer y, inner width, inner height] in egui points. The position is
    /// the OUTER top-left (winit's `set_outer_position`, which both the builder's
    /// `with_position` and `ViewportCommand::SetPosition` map to) while the size is
    /// the client-area size (`with_inner_size`) — mixing inner/outer on either side
    /// would slide the window down by the title-bar height on every launch.
    #[serde(default)]
    window: Option<[f32; 4]>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: Language::Ru,
            crf: default_crf(),
            left_resolution: Resolution::Original,
            left_preset: String::new(),
            advanced: EncodeSettings::default(),
            editing_preset: String::new(),
            presets: Vec::new(),
            presets_seeded: false,
            presets_seed_version: 0,
            key_order: default_key_order(),
            tasks: Vec::new(),
            window: None,
        }
    }
}

fn default_crf() -> u8 {
    24
}

fn default_key_order() -> Vec<String> {
    FFMPEG_KEYS
        .iter()
        .map(|(key, _, _)| (*key).to_owned())
        .collect()
}

fn add_missing_key_order(config: &mut Config) -> bool {
    let mut changed = false;
    for key in default_key_order() {
        if !config.key_order.contains(&key) {
            config.key_order.push(key);
            changed = true;
        }
    }
    changed
}

pub struct VideoCompressorApp {
    input: String,
    resolution: Resolution,
    config: Config,
    running: bool,
    progress: f32,
    status: String,
    logs: VecDeque<String>,
    receiver: Option<Receiver<WorkerEvent>>,
    command_sender: Option<Sender<WorkerCommand>>,
    paused: bool,
    stopping: bool,
    last_output: Option<PathBuf>,
    last_logged_percent: Option<u8>,
    preview_receiver: Option<Receiver<Result<compressor::PreviewPair, String>>>,
    preview_request_id: u64,
    preview_due: Option<Instant>,
    preview_loading: bool,
    preview_pending: bool,
    // Cancel flag of the currently running preview encode; the «Стоп рендер» button flips it
    // and the worker kills its FFmpeg children instead of finishing the encode.
    preview_cancel: Option<Arc<AtomicBool>>,
    // Last rendered heights of the six advanced-tab cards (codec, video, audio, keys,
    // output, presets); used to align the tile grid's horizontals.
    adv_heights: [f32; 6],
    // The stretch controller of each card (same card order as `adv_heights`). A short
    // card stretched to its row would otherwise park the whole difference under its
    // last field as a dead strip; `card_frame` spreads it over the gaps between fields
    // instead, solving for the exact per-gap value each frame so the steady state is
    // bit-identical between repaints — see `card_frame`.
    adv_spreads: [SpreadCtl; 6],
    preview_error: Option<String>,
    original_texture: Option<TextureHandle>,
    compressed_texture: Option<TextureHandle>,
    preview_aspect: f32,
    preview_position: f32,
    pair_position: f32,
    clip_position: f32,
    preview_duration_seconds: f64,
    preview_fps: f64,
    preview_zoom: f32,
    preview_pan: Vec2,
    compare_split: f32,
    dragging_split: bool,
    root_scroll_y: f32,
    root_scroll_prev: f32,
    preview_top_base: f32,
    side_tab: SideTab,
    media_mode: MediaMode,
    compare_layout: CompareLayout,
    probe_request_id: u64,
    probe_due: Option<Instant>,
    probe_receiver: Option<Receiver<Result<FileProbe, String>>>,
    file_info: Option<FileProbe>,
    size_request_id: u64,
    size_due: Option<Instant>,
    size_receiver: Option<Receiver<Result<compressor::SizeProbe, String>>>,
    estimated_size: Option<u64>,
    // Why the last size probe failed; kept so the UI can say so instead of silently
    // showing the previous (already wrong) estimate.
    size_error: Option<String>,
    size_estimating: bool,
    name_dialog: NameDialog,
    clip_request_id: u64,
    clip_due: Option<Instant>,
    clip_receiver: Option<Receiver<Result<VideoClip, String>>>,
    clip: Option<VideoClip>,
    clip_frame: usize,
    clip_playing: bool,
    clip_next_tick: Option<Instant>,
    clip_original_texture: Option<TextureHandle>,
    clip_compressed_texture: Option<TextureHandle>,
    // Background JPEG decode of one clip frame: (frame index, both sides). Playback
    // shows the finished pair and immediately queues the next frame, so the wider
    // 1920 px clips never block the UI or drop a playback tick.
    clip_decode: Option<ClipDecode>,
    // Trim handles of the in-card player, in seconds; `trim_end` stays 0.0 until the
    // probe reports the real duration, which also means "no trim applied".
    trim_start: f64,
    trim_end: f64,
    trim_drag: Option<TrimHandle>,
    // Chunked ORIGINAL-frame pipeline behind the player viewport: one decode of the
    // trimmed range per window, played from disk, so loop/scrub/seek stay smooth.
    player_receiver: Option<Receiver<Result<compressor::PlayerChunk, String>>>,
    player_request_id: u64,
    player_pending: bool,
    player_cancel: Option<Arc<AtomicBool>>,
    player_chunk_dir: Option<PathBuf>,
    player_chunk_first: usize,
    player_chunk_count: usize,
    player_fps: f64,
    player_index: usize,
    player_window_start: usize,
    player_window: VecDeque<Option<TextureHandle>>,
    player_texture: Option<TextureHandle>,
    player_aspect: f32,
    player_playing: bool,
    player_next_tick: Option<Instant>,
    // Player sound: a resident output stream whose sink queues each chunk's WAV in
    // playback order; volume is 0.0..=1.0 and mute overrides it with silence.
    player_volume: f32,
    player_muted: bool,
    player_audio: Option<PlayerAudio>,
    player_chunk_audio: Option<PathBuf>,
    player_audio_queued_first: Option<usize>,
    /// The audio chain currently inside the sink, as content frames: the source now
    /// playing starts at `src_first` and spans `src_len` seconds; `next_*` describes the
    /// source queued behind it. Together with the sink's real played position (`get_pos`)
    /// they give the true audible position for the video↔audio sync loop.
    player_audio_src_first: Option<usize>,
    player_audio_src_len: Option<f64>,
    player_audio_next_first: Option<usize>,
    player_audio_next_len: Option<f64>,
    /// `get_pos` as read on the previous sync check; a drop in it means the sink rolled
    /// onto the queued source (its clock restarted at zero) — the chain commit point.
    player_audio_prev_pos: Option<f64>,
    /// Playback was active when a trim handle grabbed: the player is frozen while the
    /// handle drags (a live window would restart the audio every tick) and resumes on
    /// release.
    trim_suspended: bool,
    /// Consecutive sync checks that found video and sound further apart than the
    /// tolerance: a single hiccup (a late tick, a decode stall) must not snap the sound
    /// back — the watchdog only re-anchors once the mismatch persists.
    player_sync_miss: u8,
    /// A press on the bar away from the handles began a scrub: the playhead tracks the
    /// pointer while the button is held, redraws from the loaded chunk for free, and the
    /// chunk under the final position is fetched when the button drops — never once per
    /// pixel crossed.
    scrub_drag: bool,
    /// Playback was active when a scrub began; it resumes when the scrub is released.
    scrub_suspended: bool,
    /// A replaced chunk whose visible tail is still needed: `(dir, first, count, next)`;
    /// drained a few frames per paint so a chunk swap never stalls the playhead in one
    /// synchronous burst.
    player_leftover: Option<(PathBuf, usize, usize, usize)>,
    /// A chunk that arrived before the playhead reached it (prefetch asks for it two
    /// seconds early on purpose): held aside and swapped in as the current chunk on the
    /// exact tick the playhead enters its window. Adopting it early teleported the
    /// playhead to the chunk head and left the frames between playhead and head with no
    /// chunk at all — which read as stutter, jumps and repeated moments.
    player_chunk_staged: Option<compressor::PlayerChunk>,
    // Hover popup next to the volume icon.
    volume_popup_open: bool,
    volume_popup_rect: Option<Rect>,
    // The player block stretched over the whole window; the transport
    // button flips it back, and so does Escape.
    player_fullscreen: bool,
    // Frame width the chunk pipeline decodes at, kept in step with the display
    // mode: the inline card needs only 480 px, the separate full-screen window
    // asks for far more or the picture comes out blurry.
    player_chunk_width: u32,
    // The «Задачи» tab: a serial queue of checked TaskItems driven through the same
    // worker API as the single-file path, with its own channels. Queue and active
    // task are task ids, so removing rows never invalidates a running queue.
    batch_running: bool,
    batch_paused: bool,
    batch_stopping: bool,
    batch_queue: VecDeque<u64>,
    batch_active: Option<u64>,
    /// Preset name recorded for the currently encoding task; shown in its status.
    batch_active_preset: String,
    batch_progress: f32,
    /// When the currently encoding task started (wall clock); feeds the
    /// «Задачи» timing readout and its projected-total bracket.
    batch_task_started: Option<Instant>,
    /// Percent already written to the journal for the running task, once per integer.
    batch_last_logged_percent: Option<u8>,
    batch_status_text: String,
    batch_receiver: Option<Receiver<WorkerEvent>>,
    batch_command_sender: Option<Sender<WorkerCommand>>,
    // Duration probes for task rows: (request id, task id, when to start).
    task_probe_due: Vec<(u64, u64, Instant)>,
    task_probe_wanted: HashMap<u64, u64>,
    task_probe_sender: Option<Sender<Result<FileProbe, String>>>,
    task_probe_receiver: Option<Receiver<Result<FileProbe, String>>>,
    task_probe_request_id: u64,
    next_task_id: u64,
    // «Перезаписать» confirmation dialog. When a row's red tickbox is clicked it
    // does not flip on: instead this dialog opens for that task id. Its checkboxes
    // decide whether the original is backed up and whether we stop asking for a
    // while. The last field is the wall-clock cutoff after which asking resumes.
    overwrite_confirm: Option<u64>,
    overwrite_confirm_backup: bool,
    overwrite_confirm_no_ask: bool,
    overwrite_no_ask_until: Option<Instant>,
    // Left single-file column rect (in viewport points) used to route file drops.
    left_column_rect: Option<Rect>,
}

/// The rodio stream guard must stay alive for playback to continue; the sink appends
/// the player's chunk WAVs to it in order.
struct PlayerAudio {
    _stream: rodio::OutputStream,
    sink: rodio::Sink,
}

/// Which trim handle the pointer grabbed on the transport bar.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrimHandle {
    Start,
    End,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum NameDialogMode {
    #[default]
    Create,
    Rename,
}

/// Modal name entry used by «+» (create) and «Переименовать» (rename) in the preset card.
#[derive(Clone, Default)]
struct NameDialog {
    open: bool,
    mode: NameDialogMode,
    name: String,
    target: String,
    error: Option<String>,
    focused_once: bool,
}

impl VideoCompressorApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut style = (*cc.egui_ctx.style_of(egui::Theme::Dark)).clone();
        style.visuals.dark_mode = true;
        style.visuals.panel_fill = BG;
        style.visuals.window_fill = CARD;
        style.visuals.override_text_color = Some(TEXT);
        style.visuals.widgets.inactive.bg_fill = CARD_HOVER;
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(31, 46, 68);
        style.visuals.widgets.active.bg_fill = ACCENT_DARK;
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(16.0, 11.0);
        cc.egui_ctx.set_style_of(egui::Theme::Dark, style);
        cc.egui_ctx.set_theme(egui::Theme::Dark);

        let config = load_config();
        let mut app = Self {
            input: String::new(),
            resolution: config.left_resolution,
            status: tr(config.language, "Готов к работе", "Ready"),
            config,
            running: false,
            progress: 0.0,
            logs: VecDeque::new(),
            receiver: None,
            command_sender: None,
            paused: false,
            stopping: false,
            last_output: None,
            last_logged_percent: None,
            preview_receiver: None,
            preview_request_id: 0,
            preview_due: None,
            preview_loading: false,
            preview_pending: false,
            preview_cancel: None,
            adv_heights: [0.0; 6],
            adv_spreads: [SpreadCtl::default(); 6],
            preview_error: None,
            original_texture: None,
            compressed_texture: None,
            preview_aspect: 16.0 / 9.0,
            preview_position: 0.25,
            pair_position: 0.25,
            clip_position: 0.0,
            preview_duration_seconds: 0.0,
            preview_fps: 30.0,
            preview_zoom: 1.0,
            preview_pan: Vec2::ZERO,
            compare_split: 0.5,
            dragging_split: false,
            root_scroll_y: 0.0,
            root_scroll_prev: 0.0,
            preview_top_base: 0.0,
            side_tab: SideTab::Compare,
            media_mode: MediaMode::Image,
            compare_layout: CompareLayout::Slider,
            probe_request_id: 0,
            probe_due: None,
            probe_receiver: None,
            file_info: None,
            size_request_id: 0,
            size_due: None,
            size_receiver: None,
            estimated_size: None,
            size_error: None,
            size_estimating: false,
            name_dialog: NameDialog::default(),
            clip_request_id: 0,
            clip_due: None,
            clip_receiver: None,
            clip: None,
            clip_frame: 0,
            clip_playing: false,
            clip_next_tick: None,
            clip_original_texture: None,
            clip_compressed_texture: None,
            clip_decode: None,
            trim_start: 0.0,
            trim_end: 0.0,
            trim_drag: None,
            player_receiver: None,
            player_request_id: 0,
            player_pending: false,
            player_cancel: None,
            player_chunk_dir: None,
            player_chunk_first: 0,
            player_chunk_count: 0,
            player_fps: compressor::PLAYER_FPS,
            player_index: 0,
            player_window_start: 0,
            player_window: VecDeque::new(),
            player_texture: None,
            player_aspect: 16.0 / 9.0,
            player_playing: false,
            player_next_tick: None,
            player_volume: 0.8,
            player_muted: false,
            player_audio: None,
            player_chunk_audio: None,
            player_audio_queued_first: None,
            player_audio_src_first: None,
            player_audio_src_len: None,
            player_audio_next_first: None,
            player_audio_next_len: None,
            player_audio_prev_pos: None,
            trim_suspended: false,
            player_sync_miss: 0,
            scrub_drag: false,
            scrub_suspended: false,
            player_leftover: None,
            player_chunk_staged: None,
            volume_popup_open: false,
            volume_popup_rect: None,
            player_fullscreen: false,
            player_chunk_width: compressor::PLAYER_INLINE_WIDTH,
            batch_running: false,
            batch_paused: false,
            batch_stopping: false,
            batch_queue: VecDeque::new(),
            batch_active: None,
            batch_active_preset: String::new(),
            batch_progress: 0.0,
            batch_task_started: None,
            batch_last_logged_percent: None,
            batch_status_text: String::new(),
            batch_receiver: None,
            batch_command_sender: None,
            task_probe_due: Vec::new(),
            task_probe_wanted: HashMap::new(),
            task_probe_sender: None,
            task_probe_receiver: None,
            task_probe_request_id: 0,
            next_task_id: 0,
            overwrite_confirm: None,
            overwrite_confirm_backup: false,
            overwrite_confirm_no_ask: false,
            overwrite_no_ask_until: None,
            left_column_rect: None,
        };
        // Rows restored from the config get fresh sizes, and a «сжат» row whose output
        // the user deleted by hand falls back to «не сжат» (its second Play button gone).
        let mut repaired = false;
        let mut max_id = 0u64;
        for task in &mut app.config.tasks {
            max_id = max_id.max(task.id);
            if let Ok(meta) = fs::metadata(&task.path)
                && meta.len() != task.size_bytes
            {
                task.size_bytes = meta.len();
                repaired = true;
            }
            if task.compressed.as_ref().is_some_and(|out| !out.is_file()) {
                task.compressed = None;
                repaired = true;
            }
            if matches!(task.status, TaskStatus::InProgress) {
                task.status = TaskStatus::NotCompressed;
                repaired = true;
            }
            if matches!(task.status, TaskStatus::Compressed { .. }) && task.compressed.is_none() {
                task.status = TaskStatus::NotCompressed;
                repaired = true;
            }
        }
        app.next_task_id = max_id + 1;
        if repaired {
            save_config(&app.config);
        }
        for task in &app.config.tasks {
            if task.duration_seconds.is_none() || task.width == 0 {
                app.task_probe_due
                    .push((app.task_probe_request_id, task.id, Instant::now()));
                app.task_probe_request_id += 1;
            }
        }
        compressor::cleanup_stale_player_dirs();
        app
    }

    /// The preset picked in the left column, or None when Custom is active.
    fn chosen_preset(&self) -> Option<&UserPreset> {
        self.config
            .presets
            .iter()
            .find(|preset| preset.name == self.config.left_preset)
    }

    /// The recipe encoding and preview actually use: the chosen preset's settings,
    /// or Custom built from the left-column CRF and resolution when none is chosen.
    fn effective_settings(&self) -> EncodeSettings {
        if let Some(preset) = self.chosen_preset() {
            return preset.settings.clone();
        }
        EncodeSettings {
            quality: self.config.crf as u32,
            resolution: self.resolution,
            ..EncodeSettings::default()
        }
    }

    /// The recipe one task row will encode with: that row's own preset, or Custom
    /// built from the left-column CRF and resolution when the row has none — the
    /// same fallback `effective_settings` uses, looked up by name instead of by
    /// the left-column selection.
    fn task_settings(&self, preset_name: &str) -> EncodeSettings {
        if let Some(preset) = self.config.presets.iter().find(|p| p.name == preset_name) {
            return preset.settings.clone();
        }
        EncodeSettings {
            quality: self.config.crf as u32,
            resolution: self.resolution,
            ..EncodeSettings::default()
        }
    }

    fn choose_file(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter(
                "Video",
                &["mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv"],
            )
            .pick_file()
        {
            self.set_input(path);
        }
    }

    fn set_input(&mut self, path: PathBuf) {
        self.input = path.to_string_lossy().into_owned();
        self.status = tr(self.config.language, "Файл выбран", "File selected");
        self.file_info = None;
        self.estimated_size = None;
        self.size_error = None;
        self.clear_clip();
        self.trim_start = 0.0;
        self.trim_end = 0.0;
        self.trim_drag = None;
        self.clear_player();
        self.original_texture = None;
        self.compressed_texture = None;
        self.schedule_probe();
        self.schedule_preview();
    }

    fn clear_clip(&mut self) {
        self.clip_playing = false;
        self.clip_next_tick = None;
        self.clip_receiver = None;
        self.clip_due = None;
        self.clip_original_texture = None;
        self.clip_compressed_texture = None;
        self.clip_decode = None;
        if let Some(clip) = self.clip.take() {
            // Remove both side directories so a regenerated clip never leaves its
            // compressed frames behind in the temp dir.
            let _ = fs::remove_dir_all(&clip.original_dir);
            let _ = fs::remove_dir_all(&clip.compressed_dir);
        }
    }

    /// The kept section in seconds, or None when the handles still span the whole file.
    /// Everything that encodes (compression, size probe, compare preview, player) works
    /// through this single source of truth.
    fn trim_option(&self) -> Option<(f64, f64)> {
        selected_trim(self.duration_seconds(), self.trim_start, self.trim_end)
    }

    fn duration_seconds(&self) -> f64 {
        self.file_info
            .as_ref()
            .map(|info| info.duration_seconds)
            .unwrap_or(0.0)
    }

    /// Last playable frame index at `PLAYER_FPS` (inclusive).
    fn last_frame_index(&self) -> usize {
        (self.trim_end.max(self.trim_start + 0.2) * compressor::PLAYER_FPS).floor() as usize
    }

    /// Drops the player pipeline, its textures and its frame files.
    fn clear_player(&mut self) {
        if let Some(token) = self.player_cancel.take() {
            token.store(true, Ordering::Relaxed);
        }
        self.player_receiver = None;
        self.player_pending = false;
        if let Some(dir) = self.player_chunk_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
        if let Some((dir, ..)) = self.player_leftover.take() {
            let _ = fs::remove_dir_all(dir);
        }
        self.drop_staged_chunk();
        self.player_chunk_first = 0;
        self.player_chunk_count = 0;
        self.player_window.clear();
        self.player_window_start = 0;
        self.player_texture = None;
        self.player_playing = false;
        self.player_next_tick = None;
        self.player_index = 0;
        self.player_chunk_audio = None;
        self.reset_audio_chain();
        self.trim_suspended = false;
        self.scrub_drag = false;
        self.scrub_suspended = false;
        self.player_sync_miss = 0;
        self.volume_popup_open = false;
        self.volume_popup_rect = None;
    }

    /// Restarts the player from the current trim start (new file or trim change).
    fn reset_player(&mut self) {
        let was_playing = self.player_playing && self.trim_end > 0.05;
        self.clear_player();
        if self.trim_end <= 0.05 {
            return;
        }
        self.player_request_id = self.player_request_id.wrapping_add(1);
        self.player_fps = compressor::PLAYER_FPS;
        self.player_index = (self.trim_start * compressor::PLAYER_FPS).round() as usize;
        self.request_player_chunk(self.trim_start);
        self.player_playing = was_playing;
    }

    /// Turns the separate full-screen player window on or off, re-decoding the
    /// chunk pipeline at the width that fits the mode being entered: the frames
    /// already loaded were cut for the other size, so keeping them would show a
    /// blurry (upscaled) or oversized (downscaled) picture in the new one.
    fn set_player_fullscreen(&mut self, on: bool) {
        if self.player_fullscreen == on {
            return;
        }
        self.player_fullscreen = on;
        self.player_chunk_width = if on {
            compressor::PLAYER_FULLSCREEN_WIDTH
        } else {
            compressor::PLAYER_INLINE_WIDTH
        };
        if self.trim_end <= 0.05 {
            return;
        }
        // The playhead stays exactly where it was; only the decode restarts,
        // from the current position rather than from the trim start.
        let position = self.player_seconds();
        let was_playing = self.player_playing;
        self.clear_player();
        self.player_request_id = self.player_request_id.wrapping_add(1);
        self.player_fps = compressor::PLAYER_FPS;
        self.player_index = (position * compressor::PLAYER_FPS).round() as usize;
        self.request_player_chunk(position);
        self.player_playing = was_playing;
    }

    fn request_player_chunk(&mut self, first_second: f64) {
        let Some(ffmpeg) = find_sibling_tool("ffmpeg.exe") else {
            return;
        };
        let input = PathBuf::from(self.input.trim());
        if !input.is_file() {
            return;
        }
        // Whatever decode held the old token has finished (or is being dropped): flip it
        // before starting the new chunk so two decodes never fight over the pipeline.
        if let Some(token) = self.player_cancel.take() {
            token.store(true, Ordering::Relaxed);
        }
        // A new request supersedes any chunk that arrived ahead of the playhead.
        self.drop_staged_chunk();
        let cancel = Arc::new(AtomicBool::new(false));
        self.player_cancel = Some(cancel.clone());
        let (sender, receiver) = mpsc::channel();
        self.player_receiver = Some(receiver);
        self.player_pending = true;
        compressor::start_player_chunk(
            self.player_request_id,
            ffmpeg,
            input,
            first_second,
            self.player_chunk_width,
            cancel,
            sender,
        );
    }

    /// Discard the chunk that arrived ahead of the playhead; any new request makes it stale.
    fn drop_staged_chunk(&mut self) {
        if let Some(staged) = self.player_chunk_staged.take() {
            let _ = fs::remove_dir_all(staged.dir);
        }
    }

    /// Make this chunk the current one, handing the replaced chunk's still-visible tail
    /// to the leftover drain: decoding that tail in one synchronous burst stalled the
    /// playhead, and the stall is what the sync loop later «corrected» — together it
    /// read as stutter and a repeated moment.
    fn swap_player_chunk(
        &mut self,
        dir: PathBuf,
        first: usize,
        count: usize,
        fps: f64,
        audio: Option<PathBuf>,
    ) {
        let old_dir = self.player_chunk_dir.replace(dir.clone());
        let (old_first, old_count) = (self.player_chunk_first, self.player_chunk_count);
        if let Some(old) = old_dir.filter(|old| *old != dir)
            && let Some((stale, ..)) = self.player_leftover.replace((old, old_first, old_count, 0))
        {
            let _ = fs::remove_dir_all(&stale);
        }
        self.player_chunk_first = first;
        self.player_chunk_count = count;
        self.player_fps = fps;
        self.player_chunk_audio = audio;
    }

    /// Swap the staged chunk in once the playhead enters its window; drop it if the
    /// playhead has already jumped past it (a seek).
    fn adopt_staged_chunk(&mut self) -> bool {
        let Some(staged) = &self.player_chunk_staged else {
            return false;
        };
        let index = self.player_index;
        if index < staged.first_frame {
            return false;
        }
        if index >= staged.first_frame + staged.frame_count {
            self.drop_staged_chunk();
            return false;
        }
        let staged = self.player_chunk_staged.take().unwrap();
        self.swap_player_chunk(
            staged.dir,
            staged.first_frame,
            staged.frame_count,
            staged.fps,
            staged.audio,
        );
        true
    }

    fn effective_volume(&self) -> f32 {
        if self.player_muted {
            0.0
        } else {
            self.player_volume
        }
    }

    /// Push the current mute/volume state to the live sink, if there is one.
    fn apply_player_volume(&self) {
        if let Some(audio) = self.player_audio.as_ref() {
            audio.sink.set_volume(self.effective_volume());
        }
    }

    /// Forget the queued sound and its chain bookkeeping, silencing the sink.
    fn reset_audio_chain(&mut self) {
        self.player_audio_queued_first = None;
        self.player_audio_src_first = None;
        self.player_audio_src_len = None;
        self.player_audio_next_first = None;
        self.player_audio_next_len = None;
        self.player_audio_prev_pos = None;
        self.player_sync_miss = 0;
        if let Some(audio) = self.player_audio.as_ref() {
            audio.sink.clear();
        }
    }

    /// Opens the audio stream once; a machine without an output device simply plays silent.
    fn init_player_audio(&mut self) -> bool {
        if self.player_audio.is_some() {
            return true;
        }
        if let Ok(stream) = rodio::OutputStreamBuilder::open_default_stream() {
            let sink = rodio::Sink::connect_new(stream.mixer());
            sink.set_volume(self.effective_volume());
            self.player_audio = Some(PlayerAudio {
                _stream: stream,
                sink,
            });
            return true;
        }
        false
    }

    /// Queue the chunk's WAV. If the sink is empty (fresh start, resume or a seek past
    /// the queued audio) the sound begins at the playhead, not at the chunk head; a
    /// sequential next chunk is appended at 0 so rodio chains it seamlessly. Either way
    /// the chain bookkeeping is updated so `player_audio_position` can tell where the
    /// audible sound really is.
    fn sync_player_audio(&mut self, chunk_first: usize, chunk_len: f64, wav: &Path) {
        use rodio::Source;
        if !self.init_player_audio() {
            return;
        }
        let empty = self
            .player_audio
            .as_ref()
            .is_some_and(|audio| audio.sink.empty());
        let anchored = empty
            || !self
                .player_audio_queued_first
                .is_some_and(|first| chunk_first > first);
        let skip = if anchored {
            if !empty {
                self.player_audio.as_ref().unwrap().sink.clear();
            }
            self.player_index.saturating_sub(chunk_first) as f64 / compressor::PLAYER_FPS
        } else {
            0.0
        };
        let skip = if skip > 0.05 { skip } else { 0.0 };
        let Ok(file) = fs::File::open(wav) else {
            return;
        };
        let Ok(source) = rodio::Decoder::new(std::io::BufReader::new(file)) else {
            return;
        };
        let audio = self.player_audio.as_ref().unwrap();
        audio
            .sink
            .append(source.skip_duration(Duration::from_secs_f64(skip)));
        // rodio's `clear` — which every anchored re-sync does first — PAUSES the sink, and
        // `append` never resumes it: without this the freshly queued source would sit in the
        // queue silent while the video keeps rolling. Resume is what keeps sound alive
        // across the chunk seam, seeks and watchdog snaps.
        audio.sink.play();
        self.player_audio_queued_first = Some(chunk_first);
        if anchored {
            self.player_audio_src_first =
                Some(chunk_first + (skip * compressor::PLAYER_FPS).round() as usize);
            self.player_audio_src_len = Some((chunk_len - skip).max(0.1));
            self.player_audio_next_first = None;
            self.player_audio_next_len = None;
            self.player_audio_prev_pos = None;
        } else {
            self.player_audio_next_first = Some(chunk_first);
            self.player_audio_next_len = Some(chunk_len);
        }
    }

    /// Where the audible sound sits in content frames (as seconds), read from the sink's
    /// own device clock plus the chain bookkeeping; `None` when no sound is playing.
    /// When `get_pos` drops, rodio has rolled onto the queued source and restarted its
    /// clock — commit the roll first so the measured position never lags a chunk behind.
    fn player_audio_position(&mut self) -> Option<f64> {
        let p = {
            let audio = self.player_audio.as_ref()?;
            if audio.sink.empty() {
                self.player_audio_prev_pos = None;
                return None;
            }
            audio.sink.get_pos().as_secs_f64()
        };
        if self
            .player_audio_prev_pos
            .is_some_and(|prev| p + 0.1 < prev)
            && let (Some(next_first), Some(next_len)) =
                (self.player_audio_next_first, self.player_audio_next_len)
        {
            self.player_audio_src_first = Some(next_first);
            self.player_audio_src_len = Some(next_len);
            self.player_audio_next_first = None;
            self.player_audio_next_len = None;
        }
        self.player_audio_prev_pos = Some(p);
        let first = self.player_audio_src_first?;
        let len = self.player_audio_src_len?;
        Some(first as f64 / compressor::PLAYER_FPS + p.min(len))
    }

    /// The playhead jumped (seek or loop): queued sound restarts at the playhead.
    fn requeue_player_audio(&mut self) {
        self.reset_audio_chain();
        if !self.player_playing {
            return;
        }
        if self.player_index < self.player_chunk_first
            || self.player_index >= self.player_chunk_first + self.player_chunk_count
        {
            // Nothing loaded covers the playhead (a loop back past the loaded chunk, or
            // a seek): request the chunk covering it, which queues its sound on arrival.
            if !self.player_pending && self.trim_drag.is_none() {
                self.player_request_id = self.player_request_id.wrapping_add(1);
                let at = (self.player_index as f64 / self.player_fps.max(1.0))
                    .clamp(self.trim_start, self.trim_end.max(self.trim_start));
                self.request_player_chunk(at);
            }
            return;
        }
        let Some(wav) = self.player_chunk_audio.clone() else {
            return;
        };
        let first = self.player_chunk_first;
        let len = self.player_chunk_count as f64 / self.player_fps.max(1.0);
        self.sync_player_audio(first, len, &wav);
        // The successor that arrived ahead of the playhead must survive the re-anchor:
        // the reset above also dropped it from the queue, and re-appending it now is
        // what keeps the 4-second seam silent instead of snapping the sound back.
        let queued_next = self.player_chunk_staged.as_ref().and_then(|staged| {
            Some((
                staged.audio.clone()?,
                staged.first_frame,
                staged.frame_count as f64 / staged.fps.max(1.0),
            ))
        });
        if let Some((wav, first, len)) = &queued_next {
            self.sync_player_audio(*first, *len, wav);
        }
    }

    fn poll_player(&mut self, ctx: &egui::Context) {
        let results = self
            .player_receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for result in results {
            match result {
                Ok(chunk) if chunk.request_id == self.player_request_id => {
                    self.player_pending = false;
                    let first_frame = chunk.first_frame;
                    let chunk_len = chunk.frame_count as f64 / chunk.fps.max(1.0);
                    let audio_wav = chunk.audio.clone();
                    // Prefetch deliberately asks for the next chunk two seconds before
                    // the playhead needs it. Swapping the loaded window early would
                    // teleport the playhead to the chunk head and strand every frame
                    // between playhead and head with no chunk to read it from — that
                    // stall-and-catch-up was the stutter and the repeated moment. Hold
                    // the early arrival instead; it swaps in on the tick the playhead
                    // enters it.
                    if first_frame > self.player_index {
                        self.drop_staged_chunk();
                        self.player_chunk_staged = Some(chunk);
                    } else {
                        self.swap_player_chunk(
                            chunk.dir,
                            first_frame,
                            chunk.frame_count,
                            chunk.fps,
                            chunk.audio,
                        );
                        self.load_player_frame(ctx, self.player_index);
                    }
                    // Sound runs ahead of the picture on purpose: the successor's WAV is
                    // queued the moment it arrives so rodio chains sources across the
                    // 4-second seam without a gap. A staged silent chunk only silences
                    // the chain when it is adopted, not before.
                    if self.player_playing {
                        if let Some(wav) = audio_wav {
                            self.sync_player_audio(first_frame, chunk_len, &wav);
                        } else if first_frame <= self.player_index {
                            self.reset_audio_chain();
                        }
                    } else {
                        self.reset_audio_chain();
                    }
                    ctx.request_repaint();
                }
                Ok(chunk) => {
                    // A stale chunk (trim moved on): drop its frames, never its successor.
                    let _ = fs::remove_dir_all(&chunk.dir);
                }
                Err(error) => {
                    self.player_pending = false;
                    if error != compressor::PREVIEW_CANCELLED {
                        self.player_playing = false;
                    }
                }
            }
        }
        if self.player_pending {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
        // Spread the replaced chunk's tail loads over subsequent paints.
        if self.player_leftover.is_some() {
            self.drain_player_leftover(ctx);
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }

    /// Decode the replaced chunk's still-missing frames a few per paint — its files are
    /// deleted only once the drain is done — keeping the texture window ahead of the
    /// playhead without ever stalling a tick.
    fn drain_player_leftover(&mut self, ctx: &egui::Context) {
        let Some((dir, first, count, start_local)) = self.player_leftover.take() else {
            return;
        };
        let mut local = start_local;
        let mut loaded = 0;
        while local < count {
            let index = first + local;
            local += 1;
            if index < self.player_window_start {
                continue;
            }
            let slot = index - self.player_window_start;
            while self.player_window.len() <= slot {
                self.player_window.push_back(None);
            }
            if self.player_window[slot].is_some() {
                continue;
            }
            let file = dir.join(format!("frame_{:04}.jpg", local));
            if let Some(image) = load_jpeg(&file) {
                self.player_window[slot] = Some(ctx.load_texture(
                    format!("player-{index}"),
                    image,
                    egui::TextureOptions::LINEAR,
                ));
                loaded += 1;
                if loaded >= 3 {
                    break;
                }
            }
        }
        if local < count {
            self.player_leftover = Some((dir, first, count, local));
        } else {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    fn load_player_frame(&mut self, ctx: &egui::Context, index: usize) {
        let Some(dir) = self.player_chunk_dir.clone() else {
            return;
        };
        if index < self.player_chunk_first
            || index >= self.player_chunk_first + self.player_chunk_count
        {
            return;
        }
        if index < self.player_window_start {
            // Scrubbed back past the eviction line: reopen the window backwards — the
            // chunk's own files still hold these frames, no new decode pass needed.
            while index < self.player_window_start {
                self.player_window.push_front(None);
                self.player_window_start -= 1;
            }
        }
        let slot = index - self.player_window_start;
        while self.player_window.len() <= slot {
            self.player_window.push_back(None);
        }
        if self.player_window[slot].is_none() {
            let file = dir.join(format!(
                "frame_{:04}.jpg",
                index - self.player_chunk_first + 1
            ));
            if let Some(image) = load_jpeg(&file) {
                self.player_aspect = image.width() as f32 / image.height().max(1) as f32;
                self.player_window[slot] = Some(ctx.load_texture(
                    format!("player-{index}"),
                    image,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
        if let Some(texture) = self.player_window[slot].clone() {
            self.player_texture = Some(texture);
        }
        // Evict decoded frames far behind the playhead so GPU memory stays bounded.
        while index > self.player_window_start + 140 {
            self.player_window.pop_front();
            self.player_window_start += 1;
        }
    }

    fn tick_player(&mut self, ctx: &egui::Context) {
        if !self.player_playing || self.running || self.trim_end <= 0.05 {
            return;
        }
        if self.trim_drag.is_some() {
            // A trim handle is being dragged: the kept window changes under the player
            // every frame, which would restart the sound over and over. The player is
            // frozen for the duration of the drag and resumes when the handle drops.
            self.player_next_tick = None;
            return;
        }
        let fps = self.player_fps.max(1.0);
        let step = Duration::from_secs_f64(1.0 / fps);
        let last = self.last_frame_index();
        let now = Instant::now();
        let mut next = self.player_next_tick.unwrap_or(now + step);
        while self.player_playing && now >= next {
            let start_index = (self.trim_start * fps).round() as usize;
            let looped = self.player_index + 1 > last;
            self.player_index = if looped {
                start_index
            } else {
                self.player_index + 1
            };
            self.adopt_staged_chunk();
            self.load_player_frame(ctx, self.player_index);
            if looped {
                self.requeue_player_audio();
            }
            next += step;
        }
        // Closed-loop sync: the sink's own clock says where the sound really is; snap it
        // back onto the video playhead whenever the two drift apart or the sound stalls.
        if self.player_playing
            && !self.player_pending
            && self.player_chunk_audio.is_some()
            && self.trim_drag.is_none()
        {
            let stalled = self
                .player_audio
                .as_ref()
                .is_some_and(|audio| audio.sink.empty());
            let drifted = self.player_audio_position().is_some_and(|audio_secs| {
                (self.player_index as f64 / fps - audio_secs).abs() > 0.3
            });
            // Only a persistent mismatch re-anchors: snapping the sound back after one
            // late tick or decode hiccup was itself heard and seen as a repeated moment.
            self.player_sync_miss = if stalled || drifted {
                self.player_sync_miss.saturating_add(1)
            } else {
                0
            };
            if self.player_sync_miss >= 2 {
                self.player_sync_miss = 0;
                self.requeue_player_audio();
            }
        } else {
            self.player_sync_miss = 0;
        }
        self.player_next_tick = Some(next);
        if self.player_playing {
            // Prefetch the next chunk two seconds before the current one runs out: the
            // audio chain must already hold the successor when the head source ends, or
            // the seam drops into a re-anchor (and an audible dropout).
            let chunk_last = self.player_chunk_first + self.player_chunk_count.saturating_sub(1);
            if !self.player_pending
                && self.player_chunk_staged.is_none()
                && self.player_chunk_count > 0
                && self.player_index + 2 * fps as usize >= chunk_last
                && chunk_last < last
            {
                let next_first = (chunk_last + 1) as f64 / fps;
                self.request_player_chunk(next_first.min(self.trim_end));
            }
            let delay = next
                .saturating_duration_since(Instant::now())
                .min(step)
                .max(Duration::from_millis(4));
            ctx.request_repaint_after(delay);
        }
    }

    fn toggle_player(&mut self, ctx: &egui::Context) {
        if self.trim_end <= 0.05 || self.running {
            return;
        }
        self.player_playing = !self.player_playing;
        if self.player_playing {
            let last = self.last_frame_index();
            if self.player_index >= last {
                self.player_index = (self.trim_start * compressor::PLAYER_FPS).round() as usize;
                self.load_player_frame(ctx, self.player_index);
            }
            self.player_next_tick = None;
            // Resume queued sound if the queue survived the pause; otherwise restart it
            // at the playhead (this also opens the output stream on first play).
            let alive = self
                .player_audio
                .as_ref()
                .is_some_and(|audio| !audio.sink.empty());
            if alive {
                let audio = self.player_audio.as_ref().unwrap();
                audio.sink.set_volume(self.effective_volume());
                audio.sink.play();
            } else {
                self.requeue_player_audio();
            }
            ctx.request_repaint_after(Duration::from_millis(40));
        } else {
            self.player_next_tick = None;
            if let Some(audio) = self.player_audio.as_ref() {
                audio.sink.pause();
            }
        }
    }

    /// Jump the playhead to `seconds`: inside the loaded chunk it is instant, outside
    /// it requests the chunk that covers the position.
    fn player_seek_to(&mut self, ctx: &egui::Context, seconds: f64) {
        let seconds = seconds.clamp(self.trim_start, self.trim_end.max(self.trim_start));
        let index = (seconds * compressor::PLAYER_FPS).round() as usize;
        self.player_index = index;
        self.player_next_tick = None;
        let in_chunk = index >= self.player_chunk_first
            && index < self.player_chunk_first + self.player_chunk_count;
        if in_chunk || self.adopt_staged_chunk() {
            // The staged chunk already holds these frames — no new decode pass needed.
            self.load_player_frame(ctx, index);
        } else {
            self.player_request_id = self.player_request_id.wrapping_add(1);
            self.request_player_chunk(seconds);
        }
        self.requeue_player_audio();
    }

    /// Trim handles moved (drag finished): the player and everything downstream restart
    /// on the new kept section.
    fn on_trim_changed(&mut self) {
        self.reset_player();
        self.schedule_preview();
    }

    /// Viewport plus transport: play/pause icon button on the left, then the trim bar
    /// with orange start/end handles; the playhead marks the frame in the viewport.
    fn draw_player_card(&mut self, ui: &mut egui::Ui, duration: f64, fullscreen: bool) {
        // --- viewport -------------------------------------------------------------
        let width = ui.available_width();
        let aspect = self.player_aspect.max(0.2);
        // Full screen gives the picture everything that is left above the
        // transport row; the inline card keeps its small fixed cap.
        let max_h = if fullscreen {
            (ui.available_height() - 92.0).max(220.0)
        } else {
            210.0
        };
        let height = (width / aspect).clamp(120.0, max_h);
        let (viewport, _) = ui.allocate_at_least(Vec2::new(width, height), egui::Sense::hover());
        let painter = ui.painter().clone();
        painter.rect_filled(viewport, 10.0, Color32::from_rgb(8, 13, 22));
        if let Some(texture) = &self.player_texture {
            let size = texture.size_vec2();
            let tex_aspect = size.x / size.y.max(1.0);
            let mut w = viewport.width();
            let mut h = w / tex_aspect;
            if h > viewport.height() {
                h = viewport.height();
                w = h * tex_aspect;
            }
            let image_rect = Rect::from_center_size(viewport.center(), Vec2::new(w, h));
            painter.image(
                texture.id(),
                image_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            let label = if self.player_pending {
                tr(self.config.language, "кадры…", "frames…")
            } else {
                tr(
                    self.config.language,
                    "проигрыватель недоступен",
                    "player unavailable",
                )
            };
            painter.text(
                viewport.center(),
                egui::Align2::CENTER_CENTER,
                label,
                FontId::proportional(13.0),
                MUTED,
            );
        }

        ui.add_space(8.0);
        // --- transport: play/pause button + trim bar + volume icon on one row ------
        let has_audio = self
            .file_info
            .as_ref()
            .is_some_and(|info| info.audio_hz.is_some());
        ui.horizontal(|ui| {
            let (button_rect, button_resp) =
                ui.allocate_at_least(Vec2::new(30.0, 26.0), egui::Sense::click());
            let center = button_rect.center();
            painter.rect_filled(button_rect, 8.0, CARD_HOVER);
            if self.player_playing {
                // pause: two bars
                for dx in [-4.5_f32, 2.5] {
                    painter.rect_filled(
                        Rect::from_min_size(center + Vec2::new(dx, -7.0), Vec2::new(4.0, 14.0)),
                        1.5,
                        if self.running { MUTED } else { ACCENT },
                    );
                }
            } else {
                // play: triangle
                painter.add(egui::Shape::convex_polygon(
                    vec![
                        center + Vec2::new(-5.0, -8.0),
                        center + Vec2::new(8.0, 0.0),
                        center + Vec2::new(-5.0, 8.0),
                    ],
                    if self.running { MUTED } else { ACCENT },
                    Stroke::NONE,
                ));
            }
            if button_resp.clicked() {
                self.toggle_player(ui.ctx());
            }
            button_resp.on_hover_cursor(egui::CursorIcon::PointingHand);

            // A fullscreen toggle always follows the volume icon (or takes
            // its slot when the clip has no audio).
            let reserve = if has_audio { 68.0 } else { 34.0 };
            let (bar_rect, bar_resp) = ui.allocate_at_least(
                Vec2::new((ui.available_width() - reserve).max(60.0), 66.0),
                egui::Sense::click_and_drag(),
            );
            self.draw_trim_bar(ui, bar_resp, bar_rect, duration);
            painter.text(
                Pos2::new(button_rect.center().x, bar_rect.top() + 42.0),
                egui::Align2::CENTER_TOP,
                timeline_time(self.player_seconds()),
                FontId::monospace(10.0),
                MUTED,
            );

            if has_audio {
                let (icon_rect, icon_resp) =
                    ui.allocate_at_least(Vec2::new(30.0, 26.0), egui::Sense::click());
                let icon = icon_rect.center();
                let interactive = !self.running;
                let icon_hovered = icon_resp.hovered();
                let hovered = interactive && (icon_hovered || self.volume_popup_open);
                painter.rect_filled(icon_rect, 8.0, if hovered { CARD_HOVER } else { CARD });
                let color = if !interactive || self.player_muted {
                    MUTED
                } else {
                    ACCENT
                };
                // speaker body pointing right
                painter.add(egui::Shape::convex_polygon(
                    vec![
                        icon + Vec2::new(-9.0, -3.0),
                        icon + Vec2::new(-5.0, -3.0),
                        icon + Vec2::new(-1.0, -7.0),
                        icon + Vec2::new(-1.0, 7.0),
                        icon + Vec2::new(-5.0, 3.0),
                        icon + Vec2::new(-9.0, 3.0),
                    ],
                    color,
                    Stroke::NONE,
                ));
                if self.player_muted {
                    // crossed bars where the waves would be
                    for (a, b) in [
                        (Vec2::new(2.0, -4.0), Vec2::new(10.0, 4.0)),
                        (Vec2::new(10.0, -4.0), Vec2::new(2.0, 4.0)),
                    ] {
                        painter.add(egui::Shape::line(
                            vec![icon + a, icon + b],
                            Stroke::new(1.8, color),
                        ));
                    }
                } else {
                    // two sound waves; egui has no arc, so short sampled polylines
                    for r in [4.5_f32, 8.5] {
                        let wave: Vec<Pos2> = (0..=6)
                            .map(|k| {
                                let a = -1.1 + (k as f32) * (2.2 / 6.0);
                                icon + Vec2::new(1.0 + r * a.cos(), r * a.sin())
                            })
                            .collect();
                        painter.add(egui::Shape::line(wave, Stroke::new(1.6, color)));
                    }
                }
                if interactive && icon_resp.clicked() {
                    self.player_muted = !self.player_muted;
                    self.apply_player_volume();
                }
                if interactive {
                    icon_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                }

                // Hover popup: a vertical volume slider above the icon. It stays open
                // while the pointer is on the icon or inside the popup itself.
                let pointer_in_popup = ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| {
                    self.volume_popup_rect
                        .is_some_and(|r| r.expand(8.0).contains(p))
                });
                self.volume_popup_open = interactive && (icon_hovered || pointer_in_popup);
                if self.volume_popup_open {
                    let frame = Frame::new()
                        .fill(CARD)
                        .stroke(Stroke::new(1.0, Color32::from_rgb(45, 60, 85)))
                        .corner_radius(10)
                        .inner_margin(8.0);
                    let area = egui::Area::new(ui.scope_id().with("player_volume"))
                        .fixed_pos(icon + Vec2::new(0.0, -10.0))
                        .pivot(egui::Align2::CENTER_BOTTOM)
                        .order(egui::Order::Foreground)
                        .show(ui, |ui| {
                            frame.show(ui, |ui| {
                                ui.set_width(30.0);
                                ui.spacing_mut().slider_width = 110.0;
                                let mut volume = self.player_volume;
                                let slider = ui.add(
                                    egui::Slider::new(&mut volume, 0.0..=1.0)
                                        .vertical()
                                        .show_value(false),
                                );
                                if slider.changed() {
                                    self.player_volume = volume;
                                    if volume > 0.001 {
                                        self.player_muted = false;
                                    }
                                    self.apply_player_volume();
                                }
                                ui.add_space(2.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}%",
                                        (self.player_volume * 100.0).round() as i32
                                    ))
                                    .size(11.0)
                                    .color(MUTED),
                                );
                            });
                        });
                    self.volume_popup_rect = Some(area.response.rect);
                } else {
                    self.volume_popup_rect = None;
                }
            }

            // Full-screen toggle, drawn as four corner brackets: they face
            // inward while collapsed («развернуть») and outward once the
            // player covers the window («свернуть»).
            let (fs_rect, fs_resp) =
                ui.allocate_at_least(Vec2::new(30.0, 26.0), egui::Sense::click());
            let fc = fs_rect.center();
            painter.rect_filled(
                fs_rect,
                8.0,
                if fs_resp.hovered() { CARD_HOVER } else { CARD },
            );
            let fs_stroke = Stroke::new(1.8, if self.running { MUTED } else { ACCENT });
            let (off, arm) = if self.player_fullscreen {
                (2.5_f32, 4.5_f32)
            } else {
                (6.5_f32, 4.5_f32)
            };
            for (sx, sy) in [(-1.0_f32, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = fc + Vec2::new(sx * off, sy * off);
                let (ax, ay) = if self.player_fullscreen {
                    (sx * arm, sy * arm)
                } else {
                    (-sx * arm, -sy * arm)
                };
                painter.line_segment([corner, corner + Vec2::new(ax, 0.0)], fs_stroke);
                painter.line_segment([corner, corner + Vec2::new(0.0, ay)], fs_stroke);
            }
            if fs_resp.clicked() {
                self.set_player_fullscreen(!self.player_fullscreen);
            }
            fs_resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tr(
                    self.config.language,
                    if self.player_fullscreen {
                        "Свернуть"
                    } else {
                        "Во весь экран"
                    },
                    if self.player_fullscreen {
                        "Collapse"
                    } else {
                        "Full screen"
                    },
                ));
        });
    }

    /// The player block living in its own OS window, opened maximized:
    /// everything the «Проигрыватель» card holds, at maximum size. Escape,
    /// the window's X button or the transport toggle end it; while it is up
    /// the inline card stays undrawn so the two copies never fight over the
    /// same widget ids.
    fn draw_player_fullscreen(&mut self, ui: &egui::Ui) {
        if !self.player_fullscreen {
            return;
        }
        let ctx = ui.ctx();
        let vp_id = egui::ViewportId::from_hash_of("player_fullscreen");

        // The window can also be ended from the outside: its own X button or
        // Alt+F4 both surface as `close_requested` on that viewport, and
        // Escape works while the main window still has the focus.
        let closed = ctx.input(|i| {
            i.raw
                .viewports
                .get(&vp_id)
                .is_some_and(|info| info.close_requested())
        });
        if closed || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.set_player_fullscreen(false);
            return;
        }

        let title = tr(self.config.language, "Проигрыватель", "Player");
        ctx.show_viewport_immediate(
            vp_id,
            egui::ViewportBuilder::default()
                .with_title(title)
                .with_maximized(true)
                .with_min_inner_size([620.0, 420.0]),
            |ui, _class| {
                // Escape inside the player window itself, or an X that the
                // parent pass above has not seen yet.
                if ui.input(|i| i.key_pressed(egui::Key::Escape) || i.viewport().close_requested())
                {
                    self.set_player_fullscreen(false);
                    return;
                }
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().inner_margin(Margin::same(18)).fill(BG))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(tr(self.config.language, "Проигрыватель", "Player"))
                                    .strong()
                                    .color(TEXT),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(tr(
                                        self.config.language,
                                        "Esc — закрыть",
                                        "Esc to close",
                                    ))
                                    .small()
                                    .color(MUTED),
                                );
                            });
                        });
                        ui.add_space(8.0);
                        let duration = self.duration_seconds();
                        self.draw_player_card(ui, duration, true);
                    });
            },
        );
    }

    /// The scroll/trim bar: track, orange handles, playhead; returns nothing. Dragging
    /// a handle clamps inside the duration; releasing restarts the player on the range.
    fn draw_trim_bar(
        &mut self,
        ui: &mut egui::Ui,
        response: egui::Response,
        rect: Rect,
        duration: f64,
    ) {
        let painter = ui.painter();
        let mid_y = rect.top() + 28.0;
        let x_of = |t: f64| rect.left() + (t / duration.max(0.001)) as f32 * rect.width();
        let track = Rect::from_min_max(
            Pos2::new(rect.left(), mid_y - 2.0),
            Pos2::new(rect.right(), mid_y + 2.0),
        );
        painter.rect_filled(track, 2.0, Color32::from_rgb(30, 42, 60));
        let kept = Rect::from_min_max(
            Pos2::new(x_of(self.trim_start), mid_y - 2.0),
            Pos2::new(x_of(self.trim_end), mid_y + 2.0),
        );
        painter.rect_filled(kept, 2.0, TRIM_ORANGE.gamma_multiply(0.55));

        // Interactions first, so this frame's paint already reflects the new state.
        if response.drag_started()
            && !self.running
            && let Some(p) = ui.input(|i| i.pointer.interact_pos())
        {
            let d_start = (p.x - x_of(self.trim_start)).abs();
            let d_end = (p.x - x_of(self.trim_end)).abs();
            if d_start.min(d_end) <= 14.0 {
                self.trim_drag = Some(if d_start <= d_end {
                    TrimHandle::Start
                } else {
                    TrimHandle::End
                });
                // Freeze the player while the handle drags: a window moving under the
                // playhead restarts the audio every tick, which is exactly the sync mess
                // this stops. The playback state is restored when the handle drops.
                self.trim_suspended = std::mem::take(&mut self.player_playing);
                if self.trim_suspended {
                    self.player_next_tick = None;
                    self.reset_audio_chain();
                }
            } else {
                // A press away from the handles begins a scrub: the player freezes for
                // its duration — a playhead chasing the pointer would restart the audio
                // on every paint — while the playhead itself tracks the pointer.
                self.scrub_drag = true;
                self.scrub_suspended = std::mem::take(&mut self.player_playing);
                if self.scrub_suspended {
                    self.player_next_tick = None;
                    self.reset_audio_chain();
                }
                let t = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64 * duration;
                self.player_seek_to(ui.ctx(), t);
            }
        }
        if response.dragged()
            && self.trim_drag.is_none()
            && self.scrub_drag
            && let Some(p) = ui.input(|i| i.pointer.interact_pos())
        {
            // Smooth scrub: while the button is held the playhead follows the pointer,
            // redrawing from the already-loaded chunk for free; chunks beyond it wait —
            // one fetch happens when the button drops, not once per pixel crossed.
            let t = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64 * duration;
            let t = t.clamp(self.trim_start, self.trim_end.max(self.trim_start));
            self.player_index = (t * compressor::PLAYER_FPS).round() as usize;
            self.player_next_tick = None;
            self.load_player_frame(ui.ctx(), self.player_index);
        }
        if response.dragged()
            && let Some(handle) = self.trim_drag
            && let Some(p) = ui.input(|i| i.pointer.interact_pos())
        {
            let t = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64 * duration;
            const MIN_GAP: f64 = 0.2;
            match handle {
                TrimHandle::Start => {
                    self.trim_start = t.clamp(0.0, (self.trim_end - MIN_GAP).max(0.0))
                }
                TrimHandle::End => self.trim_end = t.clamp(self.trim_start + MIN_GAP, duration),
            }
        }
        if response.drag_stopped() && self.trim_drag.take().is_some() {
            if self.trim_suspended {
                self.trim_suspended = false;
                self.player_playing = true;
            }
            self.on_trim_changed();
        }
        if response.drag_stopped()
            && self.trim_drag.is_none()
            && std::mem::take(&mut self.scrub_drag)
        {
            // The drop commits the scrub: fetch the chunk under the final position and
            // resume playback if it was running before the press.
            if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                let t = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64 * duration;
                self.player_seek_to(ui.ctx(), t);
            }
            if self.scrub_suspended {
                self.scrub_suspended = false;
                self.player_playing = true;
                self.player_next_tick = None;
                self.requeue_player_audio();
            }
        }

        // Handles on top, then the playhead tick between them.
        for t in [self.trim_start, self.trim_end] {
            let handle = Rect::from_min_max(
                Pos2::new(x_of(t) - 5.0, mid_y - 10.0),
                Pos2::new(x_of(t) + 5.0, mid_y + 10.0),
            );
            painter.rect_filled(handle, 4.0, TRIM_ORANGE);
        }
        if self.trim_end > 0.05 {
            let playhead = Rect::from_min_max(
                Pos2::new(x_of(self.player_seconds()) - 1.0, mid_y - 9.0),
                Pos2::new(x_of(self.player_seconds()) + 1.0, mid_y + 9.0),
            );
            painter.rect_filled(playhead, 1.0, TEXT);
        }

        let time_font = FontId::monospace(10.0);
        let label_y = mid_y + 14.0;
        painter.text(
            Pos2::new(
                (x_of(self.trim_start) + x_of(self.trim_end)) * 0.5,
                rect.top() + 2.0,
            ),
            egui::Align2::CENTER_TOP,
            timeline_time((self.trim_end - self.trim_start).max(0.0)),
            time_font.clone(),
            TRIM_ORANGE,
        );
        let start_x = x_of(self.trim_start);
        let end_x = x_of(self.trim_end);
        let end_align = if trim_time_labels_are_close(start_x, end_x) {
            egui::Align2::LEFT_TOP
        } else {
            egui::Align2::RIGHT_TOP
        };
        for (t, align) in [
            (self.trim_start, egui::Align2::LEFT_TOP),
            (self.trim_end, end_align),
        ] {
            painter.text(
                Pos2::new(x_of(t), label_y),
                align,
                timeline_time(t),
                time_font.clone(),
                TRIM_ORANGE,
            );
        }
        painter.text(
            Pos2::new(rect.right(), label_y + 15.0),
            egui::Align2::RIGHT_TOP,
            timeline_time(duration),
            time_font,
            MUTED,
        );
        if !self.running {
            response.on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
        }
    }

    fn player_seconds(&self) -> f64 {
        self.player_index as f64 / compressor::PLAYER_FPS
    }

    fn schedule_probe(&mut self) {
        self.probe_request_id = self.probe_request_id.wrapping_add(1);
        self.probe_due = Some(Instant::now() + Duration::from_millis(450));
    }

    fn start_scheduled_probe(&mut self) {
        if !self.probe_due.is_some_and(|due| Instant::now() >= due) {
            return;
        }
        self.probe_due = None;
        let input = PathBuf::from(self.input.trim());
        let Some(ffmpeg) = find_sibling_tool("ffmpeg.exe") else {
            return;
        };
        if !input.is_file() {
            return;
        }

        let (sender, receiver) = mpsc::channel();
        self.probe_receiver = Some(receiver);
        compressor::probe_file(self.probe_request_id, ffmpeg, input, sender);
    }

    fn poll_probe(&mut self, ctx: &egui::Context) {
        let results = self
            .probe_receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for result in results {
            match result {
                Ok(info) if info.request_id == self.probe_request_id => {
                    // The trim handles span the whole file until the user moves them,
                    // and the player starts showing the first kept frame.
                    self.trim_start = 0.0;
                    self.trim_end = info.duration_seconds;
                    self.file_info = Some(info);
                    self.reset_player();
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        if self.probe_due.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    fn schedule_preview(&mut self) {
        // A settings change invalidates any encode already in flight: stop it at once so the
        // encoder is free for the new render instead of queueing behind the old one.
        if let Some(token) = self.preview_cancel.take() {
            token.store(true, Ordering::Relaxed);
        }
        // The size estimate lives in the left column, so it re-runs regardless of which
        // tab is open; the compare preview stays deferred until the tab is shown.
        if !self.input.trim().is_empty() {
            self.size_request_id = self.size_request_id.wrapping_add(1);
            self.size_due = Some(Instant::now() + Duration::from_millis(600));
            self.size_estimating = true;
            self.size_error = None;
        }
        // The preview is only ever recomputed for the compare tab: while another tab is
        // open, changes just mark the preview stale and it is rebuilt on the switch.
        if self.side_tab != SideTab::Compare {
            self.preview_pending = true;
            return;
        }
        self.preview_pending = false;
        self.preview_request_id = self.preview_request_id.wrapping_add(1);
        self.preview_due = Some(Instant::now() + Duration::from_millis(450));
        self.preview_loading = true;
        self.preview_error = None;
        if self.media_mode == MediaMode::Video {
            self.clip_request_id = self.clip_request_id.wrapping_add(1);
            self.clip_due = Some(Instant::now() + Duration::from_millis(450));
            self.clip_playing = false;
            self.clip_next_tick = None;
        }
    }

    fn start_scheduled_preview(&mut self) {
        if !self.preview_due.is_some_and(|due| Instant::now() >= due) {
            return;
        }
        self.preview_due = None;
        let input = PathBuf::from(self.input.trim());
        let Some(ffmpeg) = find_sibling_tool("ffmpeg.exe") else {
            self.preview_loading = false;
            self.preview_error = Some("ffmpeg.exe not found".to_owned());
            return;
        };
        if !input.is_file() {
            self.preview_loading = false;
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        self.preview_cancel = Some(cancel.clone());
        if self.media_mode == MediaMode::Image {
            let (sender, receiver) = mpsc::channel();
            self.preview_receiver = Some(receiver);
            self.pair_position = self.preview_position;
            compressor::start_preview(
                self.preview_request_id,
                ffmpeg,
                input,
                self.effective_settings(),
                self.preview_position,
                self.trim_option(),
                cancel,
                sender,
            );
        } else {
            let (sender, receiver) = mpsc::channel();
            self.clip_receiver = Some(receiver);
            self.clip_position = self.preview_position;
            compressor::start_video_clip(
                self.clip_request_id,
                ffmpeg,
                input,
                self.effective_settings(),
                self.preview_position,
                self.trim_option(),
                cancel,
                sender,
            );
        }
    }

    /// Stops the in-flight preview render: kills its FFmpeg children and discards results.
    fn stop_preview_render(&mut self) {
        if let Some(token) = self.preview_cancel.take() {
            token.store(true, Ordering::Relaxed);
        }
        self.preview_request_id = self.preview_request_id.wrapping_add(1);
        self.clip_request_id = self.clip_request_id.wrapping_add(1);
        self.preview_due = None;
        self.clip_due = None;
        self.preview_loading = false;
        self.preview_error = None;
    }

    fn poll_preview(&mut self, ctx: &egui::Context) {
        let results = self
            .preview_receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for result in results {
            match result {
                Ok(pair) if pair.request_id == self.preview_request_id => {
                    self.preview_aspect = pair.original.width as f32 / pair.original.height as f32;
                    self.preview_duration_seconds = pair.duration_seconds;
                    self.preview_fps = pair.fps;
                    self.original_texture = Some(ctx.load_texture(
                        "preview-original",
                        egui::ColorImage::from_rgba_unmultiplied(
                            [pair.original.width, pair.original.height],
                            &pair.original.rgba,
                        ),
                        egui::TextureOptions::LINEAR,
                    ));
                    self.compressed_texture = Some(ctx.load_texture(
                        "preview-compressed",
                        egui::ColorImage::from_rgba_unmultiplied(
                            [pair.compressed.width, pair.compressed.height],
                            &pair.compressed.rgba,
                        ),
                        egui::TextureOptions::LINEAR,
                    ));
                    self.preview_zoom = 1.0;
                    self.preview_pan = Vec2::ZERO;
                    self.preview_loading = false;
                    self.preview_error = None;
                }
                Ok(_) => {}
                Err(error) => {
                    // A cancelled encode is expected (stop button or superseded render);
                    // stop_preview_render already cleared the loading state.
                    if error == compressor::PREVIEW_CANCELLED {
                        continue;
                    }
                    self.preview_loading = false;
                    self.preview_error = Some(error);
                }
            }
        }
        if self.preview_loading || self.preview_due.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn start_scheduled_size_probe(&mut self) {
        if !self.size_due.is_some_and(|due| Instant::now() >= due) {
            return;
        }
        self.size_due = None;
        let input = PathBuf::from(self.input.trim());
        let Some(ffmpeg) = find_sibling_tool("ffmpeg.exe") else {
            self.size_estimating = false;
            return;
        };
        if !input.is_file() {
            self.size_estimating = false;
            self.estimated_size = None;
            return;
        }

        let (sender, receiver) = mpsc::channel();
        self.size_receiver = Some(receiver);
        compressor::start_size_probe(
            self.size_request_id,
            ffmpeg,
            input,
            self.effective_settings(),
            self.trim_option(),
            sender,
        );
    }

    fn poll_size_probe(&mut self, ctx: &egui::Context) {
        let results = self
            .size_receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for result in results {
            match result {
                Ok(probe) if probe.request_id == self.size_request_id => {
                    self.estimated_size = Some(probe.estimated_bytes);
                    self.size_estimating = false;
                }
                Ok(_) => {}
                Err(error) => {
                    // The old estimate belongs to different settings: showing it as if it
                    // were current is how a broken recipe (e.g. AAC inside WebM) hides.
                    self.estimated_size = None;
                    self.size_error = Some(error);
                    self.size_estimating = false;
                }
            }
        }
        if self.size_due.is_some() || self.size_estimating {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    fn begin_compression(&mut self) {
        if self.batch_running {
            self.fail(tr(
                self.config.language,
                "Сначала остановите пакетную конвертацию во вкладке «Задачи»",
                "Stop the batch conversion on the Tasks tab first",
            ));
            return;
        }
        let input = PathBuf::from(self.input.trim());
        if !input.is_file() {
            self.fail(tr(
                self.config.language,
                "Выберите существующий видеофайл",
                "Choose an existing video file",
            ));
            return;
        }
        let Some(ffmpeg) = find_sibling_tool("ffmpeg.exe") else {
            self.fail(tr(
                self.config.language,
                "ffmpeg.exe не найден рядом с программой",
                "ffmpeg.exe was not found next to the app",
            ));
            return;
        };
        let settings = self.effective_settings();
        let output = match compressor::output_path(&input, &settings) {
            Ok(path) => path,
            Err(error) => {
                self.fail(error);
                return;
            }
        };

        self.logs.clear();
        self.last_logged_percent = None;
        self.last_output = None;
        self.progress = 0.0;
        self.running = true;
        self.paused = false;
        self.stopping = false;
        self.status = tr(self.config.language, "Сжатие видео…", "Compressing video…");
        let (event_sender, event_receiver) = mpsc::channel();
        let (command_sender, command_receiver) = mpsc::channel();
        self.receiver = Some(event_receiver);
        self.command_sender = Some(command_sender);
        // The player and the transport stay parked while the encoder owns FFmpeg;
        // compression encodes exactly the trimmed range shown in the player.
        self.player_playing = false;
        self.player_next_tick = None;
        self.reset_audio_chain();
        compressor::start(
            ffmpeg,
            input,
            output,
            settings,
            self.trim_option(),
            event_sender,
            command_receiver,
        );
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let events = self
            .receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();

        for event in events {
            match event {
                WorkerEvent::Log(line) => {
                    if self.logs.len() == 300 {
                        self.logs.pop_front();
                    }
                    self.logs.push_back(line);
                }
                WorkerEvent::Progress(value) => {
                    self.progress = value;
                    let percent = (value * 100.0).round().clamp(0.0, 100.0) as u8;
                    if self.last_logged_percent != Some(percent) {
                        if self.logs.len() == 300 {
                            self.logs.pop_front();
                        }
                        self.logs.push_back(format!(
                            "{}: {percent}%",
                            tr(self.config.language, "Выполнено", "Progress")
                        ));
                        self.last_logged_percent = Some(percent);
                    }
                }
                WorkerEvent::PauseChanged(paused) => {
                    self.paused = paused;
                    self.status = if paused {
                        tr(
                            self.config.language,
                            "Сжатие на паузе",
                            "Compression paused",
                        )
                    } else {
                        tr(self.config.language, "Сжатие видео…", "Compressing video…")
                    };
                    self.logs.push_back(
                        tr(
                            self.config.language,
                            if paused {
                                "Пауза"
                            } else {
                                "Сжатие продолжено"
                            },
                            if paused {
                                "Paused"
                            } else {
                                "Compression resumed"
                            },
                        )
                        .to_owned(),
                    );
                }
                WorkerEvent::ControlError(error) => {
                    self.stopping = false;
                    self.status = error.clone();
                    self.logs.push_back(format!("ERROR: {error}"));
                }
                WorkerEvent::Stopped => {
                    self.running = false;
                    self.paused = false;
                    self.stopping = false;
                    self.progress = 0.0;
                    self.command_sender = None;
                    self.status = tr(
                        self.config.language,
                        "Сжатие остановлено",
                        "Compression stopped",
                    );
                    self.logs.push_back(
                        tr(
                            self.config.language,
                            "Сжатие остановлено пользователем",
                            "Compression stopped by user",
                        )
                        .to_owned(),
                    );
                }
                WorkerEvent::Finished(result) => {
                    self.running = false;
                    self.paused = false;
                    self.stopping = false;
                    self.command_sender = None;
                    match result {
                        Ok(path) => {
                            self.progress = 1.0;
                            self.status = tr(
                                self.config.language,
                                "Видео успешно сохранено",
                                "Video saved successfully",
                            );
                            self.last_output = Some(path);
                        }
                        Err(error) => self.fail(error),
                    }
                }
            }
        }

        if self.running {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn fail(&mut self, message: String) {
        self.running = false;
        self.paused = false;
        self.stopping = false;
        self.command_sender = None;
        self.status = message.clone();
        self.logs.push_back(format!("ERROR: {message}"));
    }

    fn toggle_pause(&mut self) {
        if let Some(sender) = &self.command_sender
            && sender.send(WorkerCommand::TogglePause).is_err()
        {
            self.fail(tr(
                self.config.language,
                "Не удалось изменить состояние паузы",
                "Could not change the pause state",
            ));
        }
    }

    fn stop_compression(&mut self) {
        if self.stopping {
            return;
        }
        if let Some(sender) = &self.command_sender {
            if sender.send(WorkerCommand::Stop).is_ok() {
                self.stopping = true;
                self.status = tr(self.config.language, "Остановка…", "Stopping…");
            } else {
                self.fail(tr(
                    self.config.language,
                    "Не удалось остановить сжатие",
                    "Could not stop compression",
                ));
            }
        }
    }

    // ---------------------------------------------------------------- tasks tab

    /// Queue the duration probe for every task that lacks one yet.
    fn schedule_task_probes(&mut self) {
        let now = Instant::now();
        for task in &self.config.tasks {
            // Also re-probe rows saved by older versions that never got the
            // width/height/fps used by the «Информация» column.
            if (task.duration_seconds.is_none() || task.width == 0)
                && !self.task_probe_wanted.values().any(|t| *t == task.id)
                && !self.task_probe_due.iter().any(|(_, t, _)| *t == task.id)
            {
                self.task_probe_request_id = self.task_probe_request_id.wrapping_add(1);
                self.task_probe_due
                    .push((self.task_probe_request_id, task.id, now));
            }
        }
    }

    fn start_scheduled_task_probes(&mut self) {
        let now = Instant::now();
        let ffmpeg = find_sibling_tool("ffmpeg.exe");
        let mut ready = Vec::new();
        self.task_probe_due.retain(|(request_id, task_id, due)| {
            if *due <= now {
                ready.push((*request_id, *task_id));
                false
            } else {
                true
            }
        });
        if ready.is_empty() {
            return;
        }
        let Some(ffmpeg) = ffmpeg else {
            // No ffmpeg right now: keep the probes queued and retry a bit later.
            for (request_id, task_id) in ready {
                self.task_probe_due
                    .push((request_id, task_id, now + Duration::from_millis(2_000)));
            }
            return;
        };
        // Reuse one channel so probes started earlier are never orphaned.
        let sender = match self.task_probe_sender.clone() {
            Some(sender) if self.task_probe_receiver.is_some() => sender,
            _ => {
                let (sender, receiver) = mpsc::channel();
                self.task_probe_sender = Some(sender.clone());
                self.task_probe_receiver = Some(receiver);
                sender
            }
        };
        for (request_id, task_id) in ready {
            let Some(task) = self.config.tasks.iter().find(|t| t.id == task_id) else {
                continue;
            };
            if !task.path.is_file() {
                continue;
            }
            self.task_probe_wanted.insert(request_id, task_id);
            compressor::probe_file(
                request_id,
                ffmpeg.clone(),
                task.path.clone(),
                sender.clone(),
            );
        }
    }

    fn poll_task_probes(&mut self, ctx: &egui::Context) {
        let results = self
            .task_probe_receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for result in results {
            if let Ok(info) = result
                && let Some(task_id) = self.task_probe_wanted.remove(&info.request_id)
                && let Some(task) = self.config.tasks.iter_mut().find(|t| t.id == task_id)
            {
                task.duration_seconds = Some(info.duration_seconds);
                task.size_bytes = info.size_bytes;
                task.width = info.width;
                task.height = info.height;
                task.fps = info.fps;
            }
        }
        if !self.task_probe_due.is_empty() || !self.task_probe_wanted.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    /// True when the OS cursor currently hovers the left single-file column.
    #[cfg(target_os = "windows")]
    fn cursor_over_left_column(&self, ctx: &egui::Context) -> bool {
        let Some(column) = self.left_column_rect else {
            return false;
        };
        let mut point = WinPoint { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return false;
        }
        let Some(inner) = ctx.input(|i| i.viewport().inner_rect) else {
            return false;
        };
        let pp = ctx.pixels_per_point().max(0.01);
        let cursor = egui::pos2(point.x as f32 / pp, point.y as f32 / pp);
        inner.contains(cursor) && column.contains(cursor - inner.min.to_vec2())
    }

    #[cfg(not(target_os = "windows"))]
    fn cursor_over_left_column(&self, _ctx: &egui::Context) -> bool {
        false
    }

    /// Add dropped video files as new tasks (deduplicated by path).
    fn add_task_files(&mut self, paths: &[PathBuf]) {
        let language = self.config.language;
        let mut added = 0usize;
        for path in paths {
            if !path.is_file() || !is_video_path(path) {
                continue;
            }
            if self.config.tasks.iter().any(|t| t.path == *path) {
                continue;
            }
            let size_bytes = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
            self.next_task_id += 1;
            self.config.tasks.push(TaskItem {
                id: self.next_task_id,
                path: path.clone(),
                checked: true,
                status: TaskStatus::NotCompressed,
                compressed: None,
                duration_seconds: None,
                size_bytes,
                trim: None,
                width: 0,
                height: 0,
                fps: 0.0,
                overwrite: false,
                overwrite_backup: false,
                preset: self.config.left_preset.clone(),
            });
            added += 1;
        }
        if added > 0 {
            self.schedule_task_probes();
            save_config(&self.config);
            self.batch_status_text = tr(
                language,
                &format!("Добавлено задач: {added}"),
                &format!("Tasks added: {added}"),
            );
        }
    }

    fn remove_task(&mut self, task_id: u64) {
        if self.config.tasks.iter().any(|t| t.id == task_id) {
            self.config.tasks.retain(|t| t.id != task_id);
            self.batch_queue.retain(|id| *id != task_id);
            self.task_probe_wanted.retain(|_, t| *t != task_id);
            self.task_probe_due.retain(|(_, t, _)| *t != task_id);
            save_config(&self.config);
        }
    }

    /// Begin the queue: all checked, not-yet-compressed tasks run one after another.
    fn start_batch(&mut self) {
        if self.running || self.batch_running {
            return;
        }
        if find_sibling_tool("ffmpeg.exe").is_none() {
            self.batch_status_text = tr(
                self.config.language,
                "ffmpeg.exe не найден рядом с программой",
                "ffmpeg.exe was not found next to the app",
            );
            return;
        }
        // Every checked row goes back on the queue, finished rows included:
        // re-checking a «сжат» row and pressing «Конвертировать» must re-encode it
        // (its previous result is rewritten in place — see start_next_batch_task).
        self.batch_queue = self
            .config
            .tasks
            .iter()
            .filter(|t| t.checked && t.path.is_file())
            .map(|t| t.id)
            .collect();
        if self.batch_queue.is_empty() {
            self.batch_status_text = tr(
                self.config.language,
                "Нет отмеченных задач для конвертации",
                "No checked tasks to convert",
            );
            return;
        }
        self.batch_running = true;
        self.batch_paused = false;
        self.batch_stopping = false;
        self.batch_progress = 0.0;
        self.start_next_batch_task();
    }

    /// Append one line to the «Журнал FFmpeg» journal, capped at 300 lines.
    fn push_log(&mut self, line: impl Into<String>) {
        if self.logs.len() == 300 {
            self.logs.pop_front();
        }
        self.logs.push_back(line.into());
    }

    /// Pull the next queued task and start its worker; finish the run when empty.
    fn start_next_batch_task(&mut self) {
        while let Some(task_id) = self.batch_queue.pop_front() {
            let Some(task_index) = self.config.tasks.iter().position(|t| t.id == task_id) else {
                continue;
            };
            if !self.config.tasks[task_index].path.is_file() {
                continue;
            }
            let input = self.config.tasks[task_index].path.clone();
            // Each row encodes with its own preset (the «Пресет» column), not with
            // whatever the left column happens to show now.
            let preset_name = self.config.tasks[task_index].preset.clone();
            let settings = self.task_settings(&preset_name);
            // The row's earlier output is passed as an overwrite hint: if the
            // natural name resolves to that same file the re-run rewrites it in
            // place instead of piling up a «-2» clone. Any other free-name rule
            // still applies, and a preset that changes the container gets a fresh
            // correct extension rather than reusing the old path.
            let previous = self.config.tasks[task_index]
                .compressed
                .clone()
                .filter(|out| *out != input);
            let output =
                match compressor::output_path_with_previous(&input, &settings, previous.as_deref())
                {
                    Ok(path) => path,
                    Err(error) => {
                        self.config.tasks[task_index].status = TaskStatus::NotCompressed;
                        self.batch_status_text = error;
                        continue;
                    }
                };
            let Some(ffmpeg) = find_sibling_tool("ffmpeg.exe") else {
                self.batch_status_text = tr(
                    self.config.language,
                    "ffmpeg.exe не найден рядом с программой",
                    "ffmpeg.exe was not found next to the app",
                );
                break;
            };
            let task = &mut self.config.tasks[task_index];
            task.status = TaskStatus::InProgress;
            task.compressed = None;
            // A task added from the left block with a trim is converted trimmed.
            let trim = task.trim;
            self.batch_active_preset = preset_name;
            self.batch_active = Some(task_id);
            self.batch_progress = 0.0;
            self.batch_paused = false;
            self.batch_status_text = tr(
                self.config.language,
                "Конвертация задачи…",
                "Converting task…",
            );
            // The journal follows the batch run too, and the per-task timer starts.
            self.batch_task_started = Some(Instant::now());
            self.batch_last_logged_percent = None;
            let task_name = input
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| input.display().to_string());
            self.push_log(format!(
                "{}: {task_name}",
                tr(self.config.language, "Задача", "Task")
            ));
            let (event_sender, event_receiver) = mpsc::channel();
            let (command_sender, command_receiver) = mpsc::channel();
            self.batch_receiver = Some(event_receiver);
            self.batch_command_sender = Some(command_sender);
            compressor::start(
                ffmpeg,
                input,
                output,
                settings,
                trim,
                event_sender,
                command_receiver,
            );
            save_config(&self.config);
            return;
        }
        self.finish_batch_run();
    }

    fn finish_batch_run(&mut self) {
        self.batch_running = false;
        self.batch_paused = false;
        self.batch_stopping = false;
        self.batch_progress = 0.0;
        self.batch_active = None;
        self.batch_task_started = None;
        self.batch_command_sender = None;
        for task in &mut self.config.tasks {
            if task.status == TaskStatus::InProgress {
                task.status = TaskStatus::NotCompressed;
            }
        }
        save_config(&self.config);
    }

    fn poll_batch_worker(&mut self, ctx: &egui::Context) {
        let events = self
            .batch_receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for event in events {
            match event {
                // The batch run feeds the same «Журнал FFmpeg» journal the single
                // file uses: raw FFmpeg output, per-percent progress, and pauses.
                WorkerEvent::Log(line) => self.push_log(line),
                WorkerEvent::Progress(value) => {
                    self.batch_progress = value;
                    let percent = (value * 100.0).round().clamp(0.0, 100.0) as u8;
                    if self.batch_last_logged_percent != Some(percent) {
                        self.push_log(format!(
                            "{}: {percent}%",
                            tr(self.config.language, "Выполнено", "Progress")
                        ));
                        self.batch_last_logged_percent = Some(percent);
                    }
                }
                WorkerEvent::PauseChanged(paused) => {
                    self.batch_paused = paused;
                    self.push_log(
                        tr(
                            self.config.language,
                            if paused {
                                "Пауза"
                            } else {
                                "Сжатие продолжено"
                            },
                            if paused {
                                "Paused"
                            } else {
                                "Compression resumed"
                            },
                        )
                        .to_owned(),
                    );
                }
                WorkerEvent::ControlError(error) => {
                    self.batch_status_text = error.clone();
                    self.push_log(error);
                }
                WorkerEvent::Stopped => {
                    self.batch_task_started = None;
                    if let Some(id) = self.batch_active.take()
                        && let Some(task) = self.config.tasks.iter_mut().find(|t| t.id == id)
                        && task.status == TaskStatus::InProgress
                    {
                        task.status = TaskStatus::NotCompressed;
                    }
                    if self.batch_stopping {
                        let note = tr(
                            self.config.language,
                            "Пакетная конвертация остановлена",
                            "Batch conversion stopped",
                        );
                        self.push_log(note.clone());
                        self.batch_status_text = note;
                        self.finish_batch_run();
                    } else {
                        self.start_next_batch_task();
                    }
                }
                WorkerEvent::Finished(result) => {
                    let id = match self.batch_active.take() {
                        Some(id) => id,
                        None => continue,
                    };
                    // Stop the task timer.
                    self.batch_task_started = None;
                    let finished_preset = std::mem::take(&mut self.batch_active_preset);
                    match result {
                        Ok(path) => {
                            let out_name = path
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string());
                            // «Перезаписать»: once the encode is fully done the original
                            // is swapped for the compressed file under its own name. The
                            // swap happens before the task rows are borrowed again; a
                            // failed swap leaves the output in place and the row stays a
                            // normal «сжат» result.
                            let swap = self
                                .config
                                .tasks
                                .iter()
                                .find(|t| t.id == id)
                                .filter(|t| t.overwrite)
                                .map(|t| (t.path.clone(), t.overwrite_backup));
                            let mut overwrite_ok = false;
                            if let Some((source, backup)) = swap {
                                match finalize_overwrite(
                                    &source,
                                    &path,
                                    backup,
                                    self.config.language,
                                ) {
                                    Ok(()) => {
                                        overwrite_ok = true;
                                        self.push_log(
                                            tr(
                                                self.config.language,
                                                "Исходный файл заменён сжатым",
                                                "The source file was replaced by the compressed one",
                                            )
                                            .to_owned(),
                                        );
                                    }
                                    Err(error) => {
                                        self.push_log(error.clone());
                                        self.batch_status_text = error;
                                    }
                                }
                            }
                            if let Some(task) = self.config.tasks.iter_mut().find(|t| t.id == id) {
                                task.status = TaskStatus::Compressed {
                                    preset: finished_preset,
                                };
                                // A finished row unticks itself: «Конвертировать» then only
                                // re-runs rows the user deliberately ticks again, and the
                                // blue tickbox border shows at a glance what is already done.
                                task.checked = false;
                                if overwrite_ok {
                                    // The result now lives at the original path.
                                    task.compressed = Some(task.path.clone());
                                    if let Ok(meta) = fs::metadata(&task.path) {
                                        task.size_bytes = meta.len();
                                    }
                                } else {
                                    task.compressed = Some(path);
                                }
                            }
                            self.push_log(format!(
                                "{}: {out_name}",
                                tr(self.config.language, "Задача выполнена", "Task finished")
                            ));
                            self.batch_progress = 1.0;
                        }
                        Err(error) => {
                            if let Some(task) = self.config.tasks.iter_mut().find(|t| t.id == id) {
                                task.status = TaskStatus::NotCompressed;
                            }
                            self.push_log(format!(
                                "{}: {error}",
                                tr(self.config.language, "Ошибка задачи", "Task failed")
                            ));
                            self.batch_status_text = error;
                        }
                    }
                    save_config(&self.config);
                    if self.batch_stopping {
                        self.finish_batch_run();
                    } else {
                        self.start_next_batch_task();
                    }
                }
            }
        }
        if self.batch_running {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn toggle_batch_pause(&mut self) {
        if let Some(sender) = &self.batch_command_sender
            && sender.send(WorkerCommand::TogglePause).is_err()
        {
            self.batch_status_text = tr(
                self.config.language,
                "Не удалось изменить паузу",
                "Could not change the pause state",
            );
        }
    }

    fn stop_batch(&mut self) {
        if !self.batch_running || self.batch_stopping {
            return;
        }
        self.batch_stopping = true;
        self.batch_queue.clear();
        if let Some(sender) = &self.batch_command_sender {
            let _ = sender.send(WorkerCommand::Stop);
        } else {
            self.finish_batch_run();
        }
    }

    fn language_button(&mut self, ui: &mut egui::Ui) {
        let label = match self.config.language {
            Language::Ru => "RU",
            Language::En => "EN",
        };
        if ui
            .add_enabled(
                !self.running,
                egui::Button::new(RichText::new(label).strong()),
            )
            .clicked()
        {
            self.config.language = match self.config.language {
                Language::Ru => Language::En,
                Language::En => Language::Ru,
            };
            save_config(&self.config);
        }
    }

    fn draw_controls(&mut self, ui: &mut egui::Ui) {
        let video_card = Frame::new()
            .fill(CARD)
            .corner_radius(16)
            .stroke(Stroke::new(1.0, Color32::from_rgb(37, 50, 70)))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(378.0);
                ui.label(
                    RichText::new(tr(
                        self.config.language,
                        "1. Выберите видео",
                        "1. Choose a video",
                    ))
                    .strong()
                    .size(16.0),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let edit = ui.add_enabled(
                        !self.running,
                        egui::TextEdit::singleline(&mut self.input)
                            .desired_width(268.0)
                            .hint_text(tr(
                                self.config.language,
                                "Перетащите или выберите файл…",
                                "Drop or choose a file…",
                            )),
                    );
                    if edit.changed() {
                        self.schedule_probe();
                        self.schedule_preview();
                    }
                    if ui
                        .add_enabled(
                            !self.running,
                            egui::Button::new(tr(self.config.language, "Обзор…", "Browse…")),
                        )
                        .clicked()
                    {
                        self.choose_file();
                    }
                });
                // The box shows only the file's characteristics now — the name is already
                // in the path field above, so the row under it was pure duplication.
                let drop_text = if self.input.is_empty() {
                    tr(
                        self.config.language,
                        "Перетащите видео сюда",
                        "Drop a video here",
                    )
                } else {
                    String::new()
                };
                let meta = self
                    .file_info
                    .as_ref()
                    .map(|info| metadata_line(&self.input, info, self.config.language));
                let box_height = 50.0;
                let (rect, response) = ui.allocate_at_least(
                    Vec2::new(ui.available_width(), box_height),
                    egui::Sense::click(),
                );
                let painter = ui.painter();
                painter.rect_filled(rect, 10.0, Color32::from_rgb(13, 21, 35));
                painter.rect_stroke(
                    rect,
                    10.0,
                    Stroke::new(1.0, ACCENT_DARK),
                    egui::StrokeKind::Inside,
                );
                if !drop_text.is_empty() {
                    painter.text(
                        rect.left_top() + Vec2::new(12.0, 16.0),
                        egui::Align2::LEFT_TOP,
                        drop_text.as_str(),
                        FontId::proportional(14.0),
                        MUTED,
                    );
                }
                if let Some(meta) = &meta {
                    painter.text(
                        rect.left_center() + Vec2::new(12.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        meta.as_str(),
                        FontId::proportional(12.0),
                        MUTED,
                    );
                }
                if response.clicked() && !self.running {
                    self.choose_file();
                }

                // The in-card player: shows the trimmed section live, and the orange
                // handles set exactly what «СЖАТЬ ВИДЕО» will encode. The header with
                // its arrow collapses the whole preview/transport block as usual.
                let duration = self.duration_seconds();
                if !self.player_fullscreen && !self.input.trim().is_empty() && duration > 0.0 {
                    let header = egui::CollapsingHeader::new(
                        RichText::new(tr(self.config.language, "Проигрыватель", "Player"))
                            .strong()
                            .color(TEXT),
                    )
                    .default_open(true);
                    header.show(ui, |ui| {
                        self.draw_player_card(ui, duration, false);
                    });
                }
            });

        ui.add_space(12.0);
        // Block 2 must end where block 1 ends. The player card can push block 1
        // wider than the nominal 378 px canvas, so block 2 adopts block 1's REAL
        // outer width (minus the frame chrome both cards share) instead of its own
        // 378 px guess — one measurement, no magic constant that drifts apart.
        let settings_width = (video_card.response.rect.width() - 34.0).max(378.0);
        Frame::new()
            .fill(CARD)
            .corner_radius(16)
            .stroke(Stroke::new(1.0, Color32::from_rgb(37, 50, 70)))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(settings_width);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr(
                            self.config.language,
                            "2. Настройки сжатия",
                            "2. Compression settings",
                        ))
                        .strong()
                        .size(16.0),
                    );
                    if !self.input.trim().is_empty() {
                        let estimate = if self.size_estimating {
                            tr(self.config.language, "размер ≈ …", "size ≈ …").to_owned()
                        } else if let Some(bytes) = self.estimated_size {
                            format!(
                                "{} ≈ {}",
                                tr(self.config.language, "размер", "size"),
                                format_size(bytes, self.config.language)
                            )
                        } else if self.size_error.is_some() {
                            tr(self.config.language, "размер ≈ ?", "size ≈ ?").to_owned()
                        } else {
                            String::new()
                        };
                        if !estimate.is_empty() {
                            let failed = !self.size_estimating && self.size_error.is_some();
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let label = ui.label(
                                    RichText::new(estimate)
                                        .small()
                                        .color(if failed { DANGER } else { MUTED }),
                                );
                                if failed {
                                    label.on_hover_text(format!(
                                        "{}\n{}",
                                        tr(
                                            self.config.language,
                                            "Пробная кодировка не удалась — оценка размера невозможна",
                                            "Trial encode failed — no size estimate",
                                        ),
                                        self.size_error.clone().unwrap_or_default(),
                                    ));
                                } else {
                                    label.on_hover_text(tr(
                                        self.config.language,
                                        "Оценка по пробной кодировке нескольких секунд с этими настройками",
                                        "Estimate from a trial encode of a few seconds with these settings",
                                    ));
                                }
                            });
                        }
                    }
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new(tr(
                        self.config.language,
                        "Пресет (выбор)",
                        "Preset (choice)",
                    ))
                    .color(MUTED),
                );
                let language = self.config.language;
                let names: Vec<String> = self
                    .config
                    .presets
                    .iter()
                    .map(|preset| preset.name.clone())
                    .collect();
                let old_left = self.config.left_preset.clone();
                let mut left = old_left.clone();
                let left_label = if left.is_empty() {
                    tr(
                        language,
                        "Custom (настройки слева)",
                        "Custom (left-side settings)",
                    )
                } else {
                    left.clone()
                };
                ui.add_enabled_ui(!self.running, |ui| {
                    egui::ComboBox::from_id_salt("left_preset")
                        .selected_text(left_label)
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut left, String::new(), "Custom");
                            for name in &names {
                                ui.selectable_value(&mut left, name.clone(), name.clone());
                            }
                        });
                });
                if left != old_left {
                    self.config.left_preset = left;
                    save_config(&self.config);
                    self.schedule_preview();
                }
                if self.config.left_preset.is_empty() {
                    ui.label(RichText::new(tr(language, "Разрешение", "Resolution")).color(MUTED));
                    let old_resolution = self.resolution;
                    ui.add_enabled_ui(!self.running, |ui| {
                        egui::ComboBox::from_id_salt("resolution")
                            .selected_text(resolution_label(self.resolution, language))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for resolution in Resolution::ALL {
                                    ui.selectable_value(
                                        &mut self.resolution,
                                        resolution,
                                        resolution_label(resolution, language),
                                    );
                                }
                            });
                    });
                    ui.label(RichText::new("CRF").color(MUTED));
                    let crf = ui.add_enabled(
                        !self.running,
                        egui::Slider::new(&mut self.config.crf, 0..=51).text(tr(
                            language,
                            "качество",
                            "quality",
                        )),
                    );
                    if old_resolution != self.resolution {
                        self.config.left_resolution = self.resolution;
                        save_config(&self.config);
                        self.schedule_preview();
                    }
                    if crf.changed() {
                        save_config(&self.config);
                        self.schedule_preview();
                    }
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr(
                                language,
                                "Меньше CRF — выше качество",
                                "Lower CRF means higher quality",
                            ))
                            .small()
                            .color(MUTED),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button(tr(language, "Сбросить", "Reset")).clicked()
                            {
                                self.config.crf = 24;
                                self.resolution = Resolution::Original;
                                self.config.left_resolution = self.resolution;
                                save_config(&self.config);
                                self.schedule_preview();
                            }
                        });
                    });
                } else if let Some(preset) = self.chosen_preset() {
                    let settings = preset.settings.clone();
                    ui.label(
                        RichText::new(tr(
                            language,
                            "Разрешение и качество заданы пресетом",
                            "Resolution and quality come from the preset",
                        ))
                        .small()
                        .color(ACCENT),
                    );
                    ui.add_enabled_ui(false, |ui| {
                        egui::ComboBox::from_id_salt("resolution_preset")
                            .selected_text(resolution_label(settings.resolution, language))
                            .width(ui.available_width())
                            .show_ui(ui, |_ui| {});
                        // ProRes/DNxHR have no rate modes: their quality number is the
                        // FFmpeg profile index, bigger = better.
                        let quality_label = match settings.codec.profile_range() {
                            Some(_) => tr(language, "Профиль кодека", "Codec profile"),
                            None => match settings.rate_mode {
                                RateMode::Crf => {
                                    tr(language, "Качество (CRF)", "Quality (CRF)")
                                }
                                RateMode::Cq => {
                                    tr(language, "Качество (CQ)", "Quality (CQ)")
                                }
                                RateMode::Cbr => tr(
                                    language,
                                    "Битрейт (CBR), кбит/с",
                                    "Bitrate (CBR), kbit/s",
                                ),
                                RateMode::Vbr => tr(
                                    language,
                                    "Битрейт (VBR), кбит/с",
                                    "Bitrate (VBR), kbit/s",
                                ),
                            },
                        };
                        ui.label(RichText::new(quality_label).color(MUTED));
                        let mut quality = settings.quality;
                        let (min, max) = match settings.codec.profile_range() {
                            Some(range) => range,
                            None => match settings.rate_mode {
                                RateMode::Cbr | RateMode::Vbr => (0, 200_000),
                                _ => (0, settings.codec.quality_max()),
                            },
                        };
                        ui.add(egui::DragValue::new(&mut quality).range(min..=max).speed(0.0));
                    });
                }
            });

        ui.add_space(12.0);
        if self.running {
            // Same compact 2/3 : 1/3 row as «СЖАТЬ ВИДЕО» / «В ЗАДАЧИ».
            let language = self.config.language;
            let gap = 10.0;
            let avail = ui.available_width();
            let pause_w = ((avail - gap) * 2.0 / 3.0).max(160.0);
            let stop_w = ((avail - gap) / 3.0).max(90.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                let pause = egui::Button::new("")
                    .fill(Color32::from_rgb(246, 196, 54))
                    .corner_radius(9)
                    .min_size(Vec2::new(pause_w, 34.0));
                let pause_resp = ui.add_enabled(!self.stopping, pause);
                ui.painter().text(
                    pause_resp.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    if self.paused {
                        tr(language, "ПРОДОЛЖИТЬ", "RESUME")
                    } else {
                        tr(language, "ПАУЗА", "PAUSE")
                    },
                    FontId::proportional(12.5),
                    Color32::from_rgb(47, 38, 5),
                );
                if pause_resp.clicked() {
                    self.toggle_pause();
                }

                let stop = egui::Button::new("")
                    .fill(Color32::from_rgb(222, 62, 76))
                    .corner_radius(9)
                    .min_size(Vec2::new(stop_w, 34.0));
                let stop_resp = ui.add_enabled(!self.stopping, stop);
                ui.painter().text(
                    stop_resp.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "STOP",
                    FontId::proportional(12.5),
                    Color32::WHITE,
                );
                if stop_resp.clicked() {
                    self.stop_compression();
                }
            });
        } else {
            // One row: «СЖАТЬ ВИДЕО» takes two thirds, «В ЗАДАЧИ» one third.
            // Empty labels + centered painter text so both captions sit dead center.
            let gap = 10.0;
            let avail = ui.available_width();
            let compress_w = ((avail - gap) * 2.0 / 3.0).max(160.0);
            let task_w = ((avail - gap) / 3.0).max(90.0);
            let language = self.config.language;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                let button = egui::Button::new("")
                    .fill(ACCENT)
                    .corner_radius(9)
                    .min_size(Vec2::new(compress_w, 34.0));
                let compress_resp = ui.add(button);
                ui.painter().text(
                    compress_resp.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    tr(language, "СЖАТЬ ВИДЕО", "COMPRESS VIDEO"),
                    FontId::proportional(12.5),
                    Color32::from_rgb(5, 26, 22),
                );
                if compress_resp.clicked() {
                    save_config(&self.config);
                    self.begin_compression();
                }

                // Yellow: push the left-block file into the «Задачи» queue with the
                // settings chosen above; batch conversion itself starts on that tab.
                let add_task = egui::Button::new("")
                    .fill(Color32::from_rgb(246, 196, 54))
                    .corner_radius(9)
                    .min_size(Vec2::new(task_w, 34.0));
                let add_resp = ui.add_enabled(!self.input.is_empty(), add_task);
                ui.painter().text(
                    add_resp.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    tr(language, "В ЗАДАЧИ", "ADD TASK"),
                    FontId::proportional(12.5),
                    Color32::from_rgb(47, 38, 5),
                );
                if add_resp.clicked() {
                    let path = PathBuf::from(self.input.clone());
                    if path.is_file() {
                        // Carry the current trim so the task converts the kept
                        // section; re-pushing the same file re-applies the trim.
                        let trim = self.trim_option();
                        self.add_task_files(std::slice::from_ref(&path));
                        if let Some(task) = self.config.tasks.iter_mut().find(|t| t.path == path)
                            && !matches!(task.status, TaskStatus::InProgress)
                            && task.trim != trim
                        {
                            task.trim = trim;
                            if matches!(task.status, TaskStatus::Compressed { .. }) {
                                // The old result was cut differently — not valid now.
                                task.status = TaskStatus::NotCompressed;
                                task.compressed = None;
                            }
                            save_config(&self.config);
                        }
                    } else {
                        self.fail(tr(
                            language,
                            "Файл из левого блока не найден",
                            "The file from the left block was not found",
                        ));
                    }
                }
            });
        }

        if self.running || self.progress > 0.0 {
            ui.add(
                egui::ProgressBar::new(self.progress)
                    .animate(self.running)
                    .show_percentage()
                    .desired_width(410.0)
                    .fill(ACCENT),
            );
        }
        ui.horizontal(|ui| {
            ui.set_width(410.0);
            let status_color = if self.status.starts_with("ERROR") {
                DANGER
            } else {
                MUTED
            };
            ui.label(RichText::new(&self.status).color(status_color));
            if let Some(path) = &self.last_output {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .link(tr(self.config.language, "Показать файл", "Show file"))
                        .clicked()
                    {
                        let _ = CommandExt::show_in_explorer(path);
                    }
                });
            }
        });

        egui::CollapsingHeader::new(tr(self.config.language, "Журнал FFmpeg", "FFmpeg log"))
            .default_open(false)
            .show(ui, |ui| {
                // The log is the last block of the left column: it stretches to the
                // window's bottom edge instead of a fixed 120 px strip, so the empty
                // gap under the column is filled with readable log lines.
                let to_bottom = (ui.available_height() - 8.0).max(120.0);
                egui::ScrollArea::vertical()
                    .max_height(to_bottom)
                    .auto_shrink([false, false])
                    // Follow new log lines: the handle stays stuck to the last line
                    // until the user scrolls up, and dragging it back to the very
                    // bottom re-arms the follow. Exactly the requested semantics —
                    // egui tracks «stuck» state internally across frames.
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        // egui 0.37 ScrollArea has no min_height: pushing the
                        // inner min height up stretches a short log to the cap.
                        ui.set_min_height(to_bottom);
                        for line in &self.logs {
                            ui.label(RichText::new(line).monospace().small().color(MUTED));
                        }
                    });
            });
    }

    fn toggle_button(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
        let button =
            egui::Button::new(
                RichText::new(label)
                    .strong()
                    .color(if active { BG } else { TEXT }),
            )
            .fill(if active { ACCENT } else { CARD_HOVER })
            .corner_radius(10)
            .stroke(if active {
                Stroke::NONE
            } else {
                Stroke::new(1.0, ACCENT_DARK)
            });
        ui.add(button)
    }

    fn draw_side_tabs(&mut self, ui: &mut egui::Ui) {
        let language = self.config.language;
        let tabs = [
            (SideTab::Compare, tr(language, "Сравнение", "Compare")),
            (
                SideTab::Advanced,
                tr(language, "Доп. настройки", "Advanced"),
            ),
            (SideTab::Batch, tr(language, "Задачи", "Tasks")),
        ];
        let font_id = FontId::proportional(12.5);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            for (tab, label) in tabs {
                let selected = self.side_tab == tab;
                let (rect, response) =
                    ui.allocate_exact_size(Vec2::new(34.0, 120.0), egui::Sense::click());
                if response.clicked() {
                    self.side_tab = tab;
                    // The task table needs more width than the other tabs: extend
                    // the window so the whole table shows without clipping.
                    if tab == SideTab::Batch {
                        self.expand_viewport_for_table(ui.ctx());
                    }
                    // Changes made on other tabs only marked the preview stale; rebuild it
                    // now that the compare view is visible again.
                    if tab == SideTab::Compare && self.preview_pending {
                        self.schedule_preview();
                    }
                }
                let fill = match (selected, response.hovered()) {
                    (true, _) => ACCENT,
                    (false, true) => CARD_HOVER,
                    (false, false) => CARD,
                };
                let painter = ui.painter();
                painter.rect_filled(rect, 10.0, fill);
                painter.rect_stroke(
                    rect,
                    10.0,
                    Stroke::new(
                        1.0,
                        if selected {
                            ACCENT
                        } else {
                            Color32::from_rgb(37, 50, 70)
                        },
                    ),
                    egui::StrokeKind::Middle,
                );

                // egui 0.37 has no vertical text design, so rotate the galley by hand.
                let galley = ui.fonts_mut(|fonts| {
                    fonts.layout_no_wrap(label, font_id.clone(), if selected { BG } else { MUTED })
                });
                let size = galley.size();
                let center = rect.center();
                let mut shape = egui::epaint::TextShape::new(
                    egui::pos2(center.x - size.y / 2.0, center.y + size.x / 2.0),
                    galley,
                    Color32::PLACEHOLDER,
                );
                shape.angle = -std::f32::consts::FRAC_PI_2;
                painter.add(egui::Shape::Text(shape));
            }
        });
    }

    // -------------------------------------------------------------- «Задачи» tab

    /// Widen the window so the whole task table fits without clipping its right edge.
    fn expand_viewport_for_table(&self, ctx: &egui::Context) {
        const NEEDED_WIDTH: f32 = 1_490.0;
        let Some(inner) = ctx.input(|i| i.viewport().inner_rect) else {
            return;
        };
        if inner.width() < NEEDED_WIDTH {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(
                NEEDED_WIDTH,
                inner.height(),
            )));
        }
    }

    fn draw_batch(&mut self, ui: &mut egui::Ui) {
        let language = self.config.language;
        let running = self.batch_running;
        let show_pause = running && !self.batch_paused;

        ui.horizontal(|ui| {
            // «Конвертировать» starts the checked tasks; while a run is going it is the
            // yellow «Пауза», and it flips back to «Конвертировать» while paused.
            let convert_label = if show_pause {
                tr(language, "Пауза", "Pause")
            } else {
                tr(language, "Конвертировать", "Convert")
            };
            let convert =
                egui::Button::new(RichText::new(convert_label).strong().size(13.0).color(
                    if show_pause {
                        Color32::from_rgb(47, 38, 5)
                    } else {
                        BG
                    },
                ))
                .fill(if show_pause {
                    Color32::from_rgb(246, 196, 54)
                } else {
                    ACCENT
                });
            if ui.add_sized([210.0, 40.0], convert).clicked() {
                if running {
                    self.toggle_batch_pause();
                } else {
                    self.start_batch();
                }
            }
            let stop = egui::Button::new(
                RichText::new(tr(language, "Стоп", "Stop"))
                    .strong()
                    .size(13.0)
                    .color(if running { Color32::WHITE } else { MUTED }),
            )
            .fill(if running {
                Color32::from_rgb(222, 62, 76)
            } else {
                Color32::from_rgb(66, 42, 50)
            });
            if ui.add_sized([120.0, 40.0], stop).clicked() {
                self.stop_batch();
            }
            if !self.batch_status_text.is_empty() {
                ui.add_space(10.0);
                let note = self.batch_status_text.clone();
                ui.label(RichText::new(note).small().color(MUTED));
            }
        });
        ui.add_space(10.0);

        Frame::new()
            .fill(CARD)
            .corner_radius(16)
            .stroke(Stroke::new(1.0, Color32::from_rgb(37, 50, 70)))
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let total = self.config.tasks.len();
                let done = self
                    .config
                    .tasks
                    .iter()
                    .filter(|t| matches!(t.status, TaskStatus::Compressed { .. }))
                    .count();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr(language, "Задачи", "Tasks"))
                            .strong()
                            .size(16.0),
                    );
                    // Total / completed above the bar; the bar itself tracks the
                    // conversion of the one video currently running.
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(tr(
                                    language,
                                    &format!("Всего задач: {total} / Выполнено: {done}"),
                                    &format!("Total tasks: {total} / Done: {done}"),
                                ))
                                .small()
                                .color(MUTED),
                            );
                            ui.horizontal(|ui| {
                                // The bar and its percentage bubble are painted by
                                // hand: `ProgressBar::show_percentage` clips its label
                                // to the track itself, and an 8 px track cut the digits.
                                let progress = self.batch_progress.clamp(0.0, 1.0);
                                let (bar_area, _) = ui.allocate_exact_size(
                                    Vec2::new(300.0, 20.0),
                                    egui::Sense::hover(),
                                );
                                let bar_painter = ui.painter();
                                let track = Rect::from_center_size(
                                    bar_area.center(),
                                    Vec2::new(300.0, 8.0),
                                );
                                bar_painter.rect_filled(track, 4.0, Color32::from_rgb(13, 21, 35));
                                let filled = (track.width() * progress).clamp(8.0, track.width());
                                bar_painter.rect_filled(
                                    Rect::from_min_size(
                                        track.min,
                                        Vec2::new(filled, track.height()),
                                    ),
                                    4.0,
                                    ACCENT,
                                );
                                let digits = bar_painter.layout_no_wrap(
                                    format!("{}%", (progress * 100.0) as usize),
                                    FontId::proportional(10.0),
                                    Color32::from_rgb(235, 242, 250),
                                );
                                // The bubble rides just to the right of the filled
                                // round end, following the progress dot along the track.
                                let bubble_size = digits.size() + Vec2::new(9.0, 5.0);
                                let bubble_x = (track.min.x + filled + 8.0 + bubble_size.x * 0.5)
                                    .min(track.max.x);
                                let bubble = Rect::from_center_size(
                                    Pos2::new(bubble_x, track.center().y),
                                    bubble_size,
                                );
                                bar_painter.rect_filled(bubble, 7.0, Color32::from_rgb(8, 15, 26));
                                bar_painter.galley(
                                    bubble.center() - digits.size() * 0.5,
                                    digits,
                                    Color32::from_rgb(235, 242, 250),
                                );
                                // Wall-clock timer of the task now encoding, with the
                                // projected total runtime in green brackets next to
                                // it: elapsed time scaled up by the current percent.
                                let running = self.batch_active.is_some();
                                let elapsed = self
                                    .batch_task_started
                                    .map(|started| started.elapsed().as_secs_f64());
                                if let Some(seconds) = elapsed {
                                    ui.add_space(12.0);
                                    ui.label(
                                        RichText::new(timeline_time(seconds))
                                            .small()
                                            .color(if running { TEXT } else { MUTED }),
                                    );
                                    if running && self.batch_progress >= 0.02 {
                                        let projected =
                                            timeline_time(seconds / self.batch_progress as f64);
                                        ui.label(
                                            RichText::new(format!("({projected})"))
                                                .small()
                                                .color(ACCENT),
                                        );
                                    }
                                }
                            });
                        });
                    });
                });
                ui.add_space(8.0);
                self.draw_task_table(ui);
            });
    }

    /// The task list as a classic aligned table: every text cell is measured against
    /// its column width first (wrapping over two or three lines), the row grows to the
    /// tallest cell, and the interactive widgets are then placed into the fixed cells.
    fn draw_task_table(&mut self, ui: &mut egui::Ui) {
        let language = self.config.language;
        const COL_CHECK: f32 = 30.0;
        const COL_INFO: f32 = 170.0;
        const COL_STATUS: f32 = 84.0;
        // The word «Пресет» plus a small combobox per row; preset names like
        // «SVT-AV1 · Normal» elide inside the box rather than overflow it.
        // Widened from 120 so the row's preset combo fits its name on one line
        // in the small font without truncating (see the combo below).
        const COL_PRESET: f32 = 150.0;
        // Just the word «Действия» plus up to four compact buttons, flush left.
        const COL_ACTIONS: f32 = 102.0;
        // The word «Перезаписать» at header size plus the red tickbox.
        const COL_OVERWRITE: f32 = 96.0;
        const PAD: f32 = 6.0;
        const HEADER_H: f32 = 26.0;

        let avail = ui.available_width().max(760.0);
        let flex =
            (avail - COL_CHECK - COL_INFO - COL_STATUS - COL_PRESET - COL_ACTIONS - COL_OVERWRITE)
                .max(280.0);
        // Name gave up a fifth and path a tenth of their slices; the slack goes to
        // the two columns that were cramped: «Информация» and «Статус».
        let name_w = flex * 0.625 * 0.80;
        let folder_w = flex * 0.375 * 0.90;
        let extra = flex - name_w - folder_w;
        let info_w = COL_INFO + extra * 0.65;
        let status_w = COL_STATUS + extra * 0.35;

        // Pass 1: lay out every cell and measure the wrapped text.
        struct RowMeasure {
            name: Arc<egui::Galley>,
            folder: Arc<egui::Galley>,
            status: Arc<egui::Galley>,
            preset: Arc<egui::Galley>,
            info: [Arc<egui::Galley>; 3],
            height: f32,
        }
        let font = FontId::proportional(12.0);
        // One text line tall: a three-line probe galley gives the exact pitch, and
        // every row is at least three such lines so «Информация» always shows three.
        let line_h = ui
            .painter()
            .layout_no_wrap("M\nM\nM".to_owned(), font.clone(), Color32::PLACEHOLDER)
            .size()
            .y
            / 3.0;
        let min_content_h = line_h * 3.0;
        let rows: Vec<RowMeasure> = self
            .config
            .tasks
            .iter()
            .map(|task| {
                let layout = |text: String, color: Color32, width: f32| -> Arc<egui::Galley> {
                    let mut job =
                        egui::epaint::text::LayoutJob::simple(text, font.clone(), color, width);
                    job.wrap.break_anywhere = true;
                    ui.painter().layout_job(job)
                };
                let name_text = task
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| task.path.display().to_string());
                let folder = layout(task_folder_text(task, language), ACCENT_DARK, folder_w);
                let (status_text, status_color) = task_status_parts(&task.status, language);
                let name = layout(name_text, TEXT, name_w);
                // Status breaks at spaces, then dashes — never mid-word like the
                // other cells — and anything that still does not fit inside the
                // three lines the row has is elided with a trailing «…».
                let mut status_job = egui::epaint::text::LayoutJob::simple(
                    status_text,
                    font.clone(),
                    status_color,
                    status_w - PAD * 2.0,
                );
                status_job.wrap.max_rows = 3;
                let status = ui.painter().layout_job(status_job);
                let preset = layout(
                    task_preset_label(&task.preset, language),
                    TEXT,
                    COL_PRESET - PAD * 2.0,
                );
                let info_lines = task_info_lines(task, language);
                let info = [
                    layout(info_lines[0].clone(), MUTED, info_w - PAD * 2.0),
                    layout(info_lines[1].clone(), MUTED, info_w - PAD * 2.0),
                    layout(info_lines[2].clone(), MUTED, info_w - PAD * 2.0),
                ];
                let content = name
                    .size()
                    .y
                    .max(folder.size().y)
                    .max(status.size().y)
                    .max(min_content_h);
                RowMeasure {
                    name,
                    folder,
                    status,
                    preset,
                    info,
                    height: content + PAD * 2.0,
                }
            })
            .collect();

        // Pass 2: reserve the space, paint the chrome, then place the widgets.
        let body_h: f32 = rows.iter().map(|row| row.height).sum();
        let table_h = HEADER_H + if rows.is_empty() { 150.0 } else { body_h };
        let (table_rect, _) = ui.allocate_at_least(Vec2::new(avail, table_h), egui::Sense::hover());
        let x0 = table_rect.min.x;
        let x_name = x0 + COL_CHECK;
        let x_folder = x_name + name_w;
        let x_info = x_folder + folder_w;
        let x_status = x_info + info_w;
        let x_preset = x_status + status_w;
        let x_actions = x_preset + COL_PRESET;
        let x_overwrite = x_actions + COL_ACTIONS;
        let painter = ui.painter().clone();

        painter.rect_filled(table_rect, 10.0, CARD);
        let header_rect = Rect::from_min_size(table_rect.min, Vec2::new(avail, HEADER_H));
        painter.rect_filled(
            header_rect,
            egui::CornerRadius {
                nw: 10,
                ne: 10,
                se: 0,
                sw: 0,
            },
            Color32::from_rgb(13, 21, 35),
        );
        let head_font = FontId::proportional(11.0);
        let headers = [
            (x0, tr(language, "#", "#")),
            (x_name, tr(language, "Название", "Name")),
            (x_folder, tr(language, "Путь", "Path")),
            (x_info, tr(language, "Информация", "Information")),
            (x_status, tr(language, "Статус", "Status")),
            (x_preset, tr(language, "Пресет", "Preset")),
            (x_actions, tr(language, "Действия", "Actions")),
        ];
        for (x, label) in headers {
            painter.text(
                Pos2::new(x + 6.0, header_rect.center().y),
                egui::Align2::LEFT_CENTER,
                label,
                head_font.clone(),
                MUTED,
            );
        }
        // «Перезаписать» is a destructive option, so its header is red too.
        painter.text(
            Pos2::new(x_overwrite + 6.0, header_rect.center().y),
            egui::Align2::LEFT_CENTER,
            tr(language, "Перезаписать", "Overwrite"),
            head_font.clone(),
            DANGER,
        );
        painter.hline(
            egui::Rangef::new(header_rect.left(), header_rect.right()),
            header_rect.max.y,
            Stroke::new(1.0, Color32::from_rgb(37, 50, 70)),
        );

        if rows.is_empty() {
            painter.text(
                Pos2::new(table_rect.center().x, table_rect.center().y + 20.0),
                egui::Align2::CENTER_CENTER,
                tr(
                    language,
                    "Перетащите видеофайлы сюда, чтобы добавить задачи",
                    "Drag video files here to add tasks",
                ),
                FontId::proportional(13.0),
                MUTED,
            );
        }

        let mut row_top = table_rect.min.y + HEADER_H;
        let mut removed: Option<u64> = None;
        let mut config_changed = false;
        // Preset names for the per-row combobox, taken once: the row loop holds a
        // mutable borrow of the task vector.
        let preset_names: Vec<String> =
            self.config.presets.iter().map(|p| p.name.clone()).collect();
        for (index, measure) in rows.iter().enumerate() {
            let task = &mut self.config.tasks[index];
            let task_id = task.id;
            let row_rect =
                Rect::from_min_size(Pos2::new(x0, row_top), Vec2::new(avail, measure.height));
            if ui.rect_contains_pointer(row_rect) {
                painter.rect_filled(row_rect, 0.0, CARD_HOVER);
            } else if index % 2 == 1 {
                painter.rect_filled(row_rect, 0.0, Color32::from_rgb(21, 31, 48));
            }
            if index + 1 < rows.len() {
                painter.hline(
                    egui::Rangef::new(row_rect.left() + 4.0, row_rect.right() - 4.0),
                    row_rect.max.y,
                    Stroke::new(1.0, Color32::from_rgb(30, 42, 60)),
                );
            }
            let text_top = row_top + PAD;
            let active_task = self.batch_active == Some(task_id);

            // Tickbox: which tasks «Конвертировать» will run; locked while encoding.
            let box_rect = Rect::from_min_size(
                Pos2::new(x0 + 8.0, row_top + (measure.height - 16.0) * 0.5),
                Vec2::splat(16.0),
            );
            if active_task {
                painter.rect_filled(box_rect, 3.0, Color32::from_rgb(13, 21, 35));
                painter.rect_stroke(
                    box_rect,
                    3.0,
                    Stroke::new(1.0, MUTED),
                    egui::StrokeKind::Inside,
                );
                if task.checked {
                    painter.text(
                        box_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "✓",
                        FontId::proportional(12.0),
                        ACCENT,
                    );
                }
            } else if matches!(task.status, TaskStatus::Compressed { .. }) {
                // Already-converted row: hand-drawn box with a blue border so «сжат»
                // is visible without reading the status column. Still clickable —
                // ticking it again is how a re-conversion is requested.
                let tick = ui.interact(
                    box_rect,
                    egui::Id::unique(("tick", task_id)),
                    egui::Sense::click(),
                );
                if tick.clicked() {
                    task.checked = !task.checked;
                    config_changed = true;
                }
                painter.rect_filled(
                    box_rect,
                    3.0,
                    if tick.hovered() {
                        CARD_HOVER
                    } else {
                        Color32::from_rgb(13, 21, 35)
                    },
                );
                painter.rect_stroke(
                    box_rect,
                    3.0,
                    Stroke::new(1.5, DONE_BLUE),
                    egui::StrokeKind::Inside,
                );
                if task.checked {
                    painter.text(
                        box_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "✓",
                        FontId::proportional(12.0),
                        ACCENT,
                    );
                }
            } else {
                let check = ui.put(box_rect, egui::Checkbox::new(&mut task.checked, ""));
                config_changed |= check.changed();
            }

            painter.galley(
                Pos2::new(x_name + 6.0, text_top),
                measure.name.clone(),
                TEXT,
            );

            // Folder cell: the containing folder's name, clickable to open it.
            let folder_rect = Rect::from_min_size(
                Pos2::new(x_folder, row_top),
                Vec2::new(folder_w, measure.height),
            );
            let folder_resp = ui.interact(
                folder_rect,
                egui::Id::unique(("folder", task_id)),
                egui::Sense::click(),
            );
            let folder_pos = Pos2::new(x_folder + 6.0, text_top);
            if folder_resp.hovered() {
                let galley = {
                    let mut job = egui::epaint::text::LayoutJob::simple(
                        task_folder_text(task, language),
                        font.clone(),
                        ACCENT,
                        folder_w,
                    );
                    job.wrap.break_anywhere = true;
                    painter.layout_job(job)
                };
                painter.galley(folder_pos, galley, TEXT);
            } else {
                painter.galley(folder_pos, measure.folder.clone(), TEXT);
            }
            if folder_resp.clicked()
                && let Some(dir) = task.path.parent()
            {
                let _ = CommandExt::open_folder(dir);
            }

            // «Информация»: three stacked lines at one line pitch, always three rows
            // tall even when a line is empty.
            let info_pos = Pos2::new(x_info + 6.0, text_top);
            painter.galley(info_pos, measure.info[0].clone(), TEXT);
            painter.galley(
                info_pos + Vec2::new(0.0, line_h),
                measure.info[1].clone(),
                TEXT,
            );
            painter.galley(
                info_pos + Vec2::new(0.0, line_h * 2.0),
                measure.info[2].clone(),
                TEXT,
            );
            painter.galley(
                Pos2::new(x_status + 6.0, text_top),
                measure.status.clone(),
                TEXT,
            );

            // «Пресет»: the recipe this row will encode with. The row starts out with
            // the preset chosen in the left column when it was added, but it can be
            // changed afterwards without re-adding the task — the batch run reads this
            // column per task. Locked while this row is encoding.
            if active_task {
                painter.galley(
                    Pos2::new(x_preset + 6.0, text_top),
                    measure.preset.clone(),
                    TEXT,
                );
            } else {
                let combo_rect = Rect::from_min_size(
                    Pos2::new(x_preset + PAD, row_top + (measure.height - 24.0) * 0.5),
                    Vec2::new(COL_PRESET - PAD * 2.0, 24.0),
                );
                let mut new_preset = task.preset.clone();
                let current_label = task_preset_label(&new_preset, language);
                // ComboBox is not a Widget in this egui, but a closure returning a
                // Response is — `put` centers and justifies it inside the cell.
                ui.put(combo_rect, |ui: &mut egui::Ui| {
                    egui::ComboBox::from_id_salt(("task_preset", task_id))
                        // Small text + truncate: the label must stay on one line so
                        // the combo never grows past the row's height; a long name
                        // ends in «…» instead (hover-free by design — the full name
                        // is in the dropdown).
                        .selected_text(RichText::new(current_label).small())
                        .truncate()
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut new_preset,
                                String::new(),
                                tr(language, "Custom", "Custom"),
                            );
                            for name in &preset_names {
                                ui.selectable_value(&mut new_preset, name.clone(), name.clone());
                            }
                        })
                        .response
                });
                if new_preset != task.preset {
                    task.preset = new_preset;
                    config_changed = true;
                }
            }

            // Actions: play the original, play the compressed result (once it exists),
            // and remove the task. The cross is hidden for the row that is encoding.
            // These are flat glyph hitboxes rather than egui::Button: a Button grows
            // its hover outline by twice the button padding, which bled into the
            // neighbouring button here.
            let action_y = row_top + (measure.height - 26.0) * 0.5;
            let flat_action = |rect: Rect, glyph: &str, color: Color32, tag: &'static str| {
                let resp =
                    ui.interact(rect, egui::Id::unique((tag, task_id)), egui::Sense::click());
                if resp.hovered() {
                    painter.rect_filled(rect, 6.0, Color32::from_rgb(28, 41, 60));
                }
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    glyph,
                    FontId::proportional(13.0),
                    color,
                );
                resp
            };
            // Both play glyphs are painted triangles rather than typeset "▶": some
            // font stacks hand that character to a colour emoji face which ignores
            // the requested colour, and then both play buttons looked identical.
            let play_triangle = |rect: Rect, size: f32, color: Color32| {
                egui::Shape::rotated_triangle(
                    Rect::from_center_size(rect.center(), Vec2::splat(size)),
                    -std::f32::consts::TAU / 4.0,
                    color,
                )
            };
            let play_rect =
                Rect::from_min_size(Pos2::new(x_actions + 2.0, action_y), Vec2::new(23.0, 26.0));
            let play_resp = ui.interact(
                play_rect,
                egui::Id::unique(("play", task_id)),
                egui::Sense::click(),
            );
            if play_resp.hovered() {
                painter.rect_filled(play_rect, 6.0, Color32::from_rgb(28, 41, 60));
            }
            painter.add(play_triangle(play_rect, 11.0, ACCENT));
            if play_resp.clicked() {
                let _ = CommandExt::open_file(&task.path);
            }
            play_resp.on_hover_text(tr(language, "Открыть оригинал", "Play the original"));
            let mut slot = 1;
            // After an «overwrite» swap the result sits at the original path, so the
            // second (blue) play button would just duplicate the first — skip it.
            if let Some(compressed) = task.compressed.clone().filter(|out| *out != task.path) {
                let play2_rect = Rect::from_min_size(
                    Pos2::new(x_actions + 2.0 + 25.0 * slot as f32, action_y),
                    Vec2::new(23.0, 26.0),
                );
                let play2_resp = ui.interact(
                    play2_rect,
                    egui::Id::unique(("play2", task_id)),
                    egui::Sense::click(),
                );
                if play2_resp.hovered() {
                    painter.rect_filled(play2_rect, 6.0, Color32::from_rgb(28, 41, 60));
                }
                // Slightly smaller and unmistakably blue next to the mint original.
                painter.add(play_triangle(
                    play2_rect,
                    9.5,
                    Color32::from_rgb(77, 157, 255),
                ));
                if play2_resp.clicked() {
                    if compressed.is_file() {
                        let _ = CommandExt::open_file(&compressed);
                    } else {
                        // The user deleted the result by hand: the button disappears
                        // and the row goes back to «не сжат».
                        task.compressed = None;
                        if matches!(task.status, TaskStatus::Compressed { .. }) {
                            task.status = TaskStatus::NotCompressed;
                        }
                        self.batch_status_text = tr(
                            language,
                            "Сжатое видео удалено из папки",
                            "The compressed file was deleted from its folder",
                        );
                        config_changed = true;
                    }
                }
                play2_resp.on_hover_text(tr(
                    language,
                    "Открыть сжатое видео",
                    "Play the compressed video",
                ));
                slot += 1;
            }
            if !active_task {
                let cross_resp = flat_action(
                    Rect::from_min_size(
                        Pos2::new(x_actions + 2.0 + 25.0 * slot as f32, action_y),
                        Vec2::new(23.0, 26.0),
                    ),
                    "✕",
                    DANGER,
                    "cross",
                );
                if cross_resp.clicked() {
                    removed = Some(task_id);
                }
                cross_resp.on_hover_text(tr(language, "Убрать задачу", "Remove the task"));
            }

            // «Перезаписать»: a bright red tickbox, off by default. Ticking it does
            // not flip the flag straight away — it opens a confirmation dialog first,
            // because replacing the original file is destructive. Unticking is safe and
            // immediate. While a «do not ask for an hour» grace is running the tick is
            // applied without the dialog. Locked while this row is encoding.
            let ow_rect = Rect::from_min_size(
                Pos2::new(x_overwrite + 8.0, row_top + (measure.height - 16.0) * 0.5),
                Vec2::splat(16.0),
            );
            let ow_resp = ui.interact(
                ow_rect,
                egui::Id::unique(("ow", task_id)),
                egui::Sense::click(),
            );
            if active_task {
                painter.rect_filled(ow_rect, 3.0, Color32::from_rgb(13, 21, 35));
                painter.rect_stroke(
                    ow_rect,
                    3.0,
                    Stroke::new(1.0, DANGER.linear_multiply(0.5)),
                    egui::StrokeKind::Inside,
                );
            } else {
                painter.rect_stroke(
                    ow_rect,
                    3.0,
                    Stroke::new(1.5, DANGER),
                    egui::StrokeKind::Inside,
                );
                if task.overwrite {
                    painter.rect_filled(ow_rect.shrink(3.0), 1.5, DANGER);
                    painter.text(
                        ow_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "✓",
                        FontId::proportional(11.0),
                        Color32::WHITE,
                    );
                }
                if ow_resp.clicked() {
                    if task.overwrite {
                        task.overwrite = false;
                        task.overwrite_backup = false;
                        config_changed = true;
                    } else {
                        let grace_active = self
                            .overwrite_no_ask_until
                            .is_some_and(|until| Instant::now() < until);
                        if grace_active {
                            task.overwrite = true;
                            task.overwrite_backup = false;
                            config_changed = true;
                        } else {
                            self.overwrite_confirm_backup = false;
                            self.overwrite_confirm_no_ask = false;
                            self.overwrite_confirm = Some(task_id);
                        }
                    }
                }
                ow_resp.on_hover_text(tr(
                    language,
                    "Перезаписать исходник сжатым файлом",
                    "Overwrite the source with the compressed file",
                ));
            }
            row_top = row_rect.max.y;
        }

        if let Some(task_id) = removed {
            self.remove_task(task_id);
        }
        if config_changed {
            save_config(&self.config);
        }
    }

    /// Persist the advanced draft and mark the preview stale: while another tab is open
    /// nothing is recomputed, the compare view rebuilds it on the next switch.
    fn advanced_changed(&mut self) {
        save_config(&self.config);
        self.schedule_preview();
    }

    fn draw_advanced(&mut self, ui: &mut egui::Ui) {
        // Tile layout: 3 rows × 2 columns. Left — the video chain «Качество» / «Видео» /
        // «Куда сохранять»; right — «FFMPEG ключи» / «Аудио» / «Пресеты». Heights are the
        // real frame rects returned by each card (never a cursor diff — that would fold
        // in item spacing and inflate every frame).
        let column_gap = 12.0;
        let row_gap = 10.0;
        let avail = ui.available_width();
        let column_width = ((avail - column_gap) * 0.46).clamp(280.0, 520.0);
        let side_space = (avail - 2.0 * column_width - column_gap).max(0.0) * 0.5;
        // Three rows, each stretched to its OWN pair max (never a global or summed
        // height — that packs dead space into the shorter card). Equal row heights plus
        // a fixed gap make every row's top edges level, and the per-card `min_height`
        // makes each row's bottom edges level too. Left column: Качество / Видео /
        // Куда сохранять; right column: Ключи / Аудио / Пресеты.
        let h = self.adv_heights;
        let row_top = h[0].max(h[2]);
        let row_mid = h[1].max(h[3]);
        let row_bot = h[4].max(h[5]);
        // Spread state is a local so the cards can get `&mut self` for their settings
        // and `&mut spreads` for the stretch controller at the same time.
        let mut spreads = self.adv_spreads;
        ui.horizontal_top(|ui| {
            ui.add_space(side_space);
            ui.vertical(|ui| {
                ui.set_width(column_width);
                self.adv_heights[0] = self.card_codec(ui, row_top, &mut spreads);
                ui.add_space(row_gap);
                self.adv_heights[1] = self.card_video(ui, row_mid, &mut spreads);
                ui.add_space(row_gap);
                self.adv_heights[4] = self.card_output(ui, row_bot, &mut spreads);
            });
            ui.add_space(column_gap);
            ui.vertical(|ui| {
                ui.set_width(column_width);
                self.adv_heights[2] = self.card_keys(ui, row_top, &mut spreads);
                ui.add_space(row_gap);
                self.adv_heights[3] = self.card_audio(ui, row_mid, &mut spreads);
                ui.add_space(row_gap);
                self.adv_heights[5] = self.card_presets(ui, row_bot, &mut spreads);
            });
        });
        self.adv_spreads = spreads;
    }

    fn card_codec(
        &mut self,
        ui: &mut egui::Ui,
        min_height: f32,
        spreads: &mut [SpreadCtl; 6],
    ) -> f32 {
        let language = self.config.language;
        let before = self.config.advanced.clone();
        let settings = &mut self.config.advanced;
        let rect = card_frame(
            ui,
            tr(language, "Качество", "Quality"),
            min_height,
            &mut spreads[0],
            |ui| {
                field_label(ui, "Формат", "Container", language);
                combo(
                    ui,
                    "adv_container",
                    &mut settings.container,
                    &Container::ALL,
                    language,
                    container_label,
                );
                field_label(ui, "Кодек", "Codec", language);
                combo(
                    ui,
                    "adv_codec",
                    &mut settings.codec,
                    &VideoCodec::ALL,
                    language,
                    codec_label,
                );
                match settings.codec.profile_range() {
                    // All-intra editing codecs: the quality number is the FFmpeg
                    // profile index, bigger = better. Rate modes do not exist for
                    // them, so the selector is hidden rather than lying about it.
                    Some((min, max)) => {
                        field_label(
                            ui,
                            "Профиль (больше — лучше)",
                            "Profile (higher is better)",
                            language,
                        );
                        ui.add(egui::DragValue::new(&mut settings.quality).range(min..=max));
                    }
                    None => {
                        field_label(ui, "Режим", "Rate mode", language);
                        combo(
                            ui,
                            "adv_rate_mode",
                            &mut settings.rate_mode,
                            &RateMode::ALL,
                            language,
                            rate_mode_label,
                        );
                        match settings.rate_mode {
                            RateMode::Crf => {
                                field_label(
                                    ui,
                                    "CRF (меньше — лучше)",
                                    "CRF (lower is better)",
                                    language,
                                );
                                ui.add(
                                    egui::DragValue::new(&mut settings.quality)
                                        .range(0..=settings.codec.quality_max()),
                                );
                            }
                            RateMode::Cq => {
                                field_label(ui, "Качество CQ", "CQ quality", language);
                                ui.add(
                                    egui::DragValue::new(&mut settings.quality)
                                        .range(0..=settings.codec.quality_max()),
                                );
                            }
                            RateMode::Cbr => {
                                field_label(ui, "Битрейт, кбит/с", "Bitrate, kbit/s", language);
                                ui.add(
                                    egui::DragValue::new(&mut settings.quality)
                                        .range(50..=200_000)
                                        .suffix(" кбит/с"),
                                );
                            }
                            RateMode::Vbr => {
                                field_label(
                                    ui,
                                    "Мин. битрейт, кбит/с",
                                    "Minimum bitrate, kbit/s",
                                    language,
                                );
                                ui.add(
                                    egui::DragValue::new(&mut settings.min_kbps)
                                        .range(50..=200_000)
                                        .suffix(" кбит/с"),
                                );
                                field_label(
                                    ui,
                                    "Макс. битрейт, кбит/с",
                                    "Maximum bitrate, kbit/s",
                                    language,
                                );
                                ui.add(
                                    egui::DragValue::new(&mut settings.max_kbps)
                                        .range(50..=200_000)
                                        .suffix(" кбит/с"),
                                );
                            }
                        }
                    }
                }
                if EncoderSpeed::applies(settings.codec, settings.hwaccel) {
                    field_label(ui, "Скорость кодирования", "Encoding speed", language);
                    // libaom and libvpx stop at cpu-used 8; SVT-AV1 goes up to 12.
                    let items = match settings.codec {
                        VideoCodec::Av1 => &EncoderSpeed::ALL[..],
                        _ => &EncoderSpeed::ALL[..9],
                    };
                    combo(
                        ui,
                        "adv_speed_class",
                        &mut settings.speed_class,
                        items,
                        language,
                        speed_class_label,
                    );
                    ui.label(
                        RichText::new(tr(
                            language,
                            "меньше — файл мельче и дольше; больше — быстрее и крупнее",
                            "lower — smaller file and slower; higher — faster and bigger",
                        ))
                        .color(MUTED),
                    );
                }
                field_label(ui, "Разрешение", "Resolution", language);
                combo(
                    ui,
                    "adv_resolution",
                    &mut settings.resolution,
                    &Resolution::ALL,
                    language,
                    resolution_label,
                );
            },
        );
        if self.config.advanced != before {
            self.advanced_changed();
        }
        rect.height()
    }

    fn card_video(
        &mut self,
        ui: &mut egui::Ui,
        min_height: f32,
        spreads: &mut [SpreadCtl; 6],
    ) -> f32 {
        let language = self.config.language;
        let before = self.config.advanced.clone();
        let settings = &mut self.config.advanced;
        let rect = card_frame(
            ui,
            tr(language, "Видео", "Video"),
            min_height,
            &mut spreads[1],
            |ui| {
                field_label(ui, "Частота кадров", "Frame rate", language);
                combo(
                    ui,
                    "adv_fps",
                    &mut settings.fps,
                    &FPS_OPTIONS,
                    language,
                    fps_label,
                );
                field_label(ui, "Цветовое пространство", "Pixel format", language);
                combo(
                    ui,
                    "adv_pixel_format",
                    &mut settings.pixel_format,
                    &PixelFormat::ALL,
                    language,
                    pixel_format_label,
                );
                field_label(
                    ui,
                    "Интервал ключевых кадров",
                    "Keyframe interval",
                    language,
                );
                combo(
                    ui,
                    "adv_gop",
                    &mut settings.gop_seconds,
                    &GOP_OPTIONS,
                    language,
                    gop_label,
                );
                field_label(
                    ui,
                    "Аппаратное ускорение",
                    "Hardware acceleration",
                    language,
                );
                combo(
                    ui,
                    "adv_hwaccel",
                    &mut settings.hwaccel,
                    &HwAccel::ALL,
                    language,
                    hwaccel_label,
                );
                ui.checkbox(
                    &mut settings.faststart,
                    tr(
                        language,
                        "Оптимизация для веба",
                        "Optimize for web playback",
                    ),
                );
                ui.checkbox(
                    &mut settings.strip_metadata,
                    tr(language, "Очистка метаданных", "Clear metadata"),
                );
                ui.checkbox(
                    &mut settings.keep_chapters,
                    tr(language, "Сохранить главы", "Keep chapters"),
                );
            },
        );
        if self.config.advanced != before {
            self.advanced_changed();
        }
        rect.height()
    }

    fn card_audio(
        &mut self,
        ui: &mut egui::Ui,
        min_height: f32,
        spreads: &mut [SpreadCtl; 6],
    ) -> f32 {
        let language = self.config.language;
        let before = self.config.advanced.clone();
        let settings = &mut self.config.advanced;
        let rect = card_frame(
            ui,
            tr(language, "Аудио", "Audio"),
            min_height,
            &mut spreads[3],
            |ui| {
                ui.checkbox(
                    &mut settings.audio_enabled,
                    RichText::new(tr(language, "ВКЛ. Аудио", "Audio ON")).strong(),
                );
                ui.add_space(4.0);
                ui.add_enabled_ui(settings.audio_enabled, |ui| {
                    field_label(ui, "Аудио кодек", "Audio codec", language);
                    combo(
                        ui,
                        "adv_audio_codec",
                        &mut settings.audio_codec,
                        &AudioCodec::ALL,
                        language,
                        audio_codec_label,
                    );
                    field_label(ui, "Битрейт", "Bitrate", language);
                    combo(
                        ui,
                        "adv_audio_bitrate",
                        &mut settings.audio_bitrate,
                        &AUDIO_BITRATES,
                        language,
                        audio_bitrate_label,
                    );
                    field_label(ui, "Каналы", "Channels", language);
                    combo(
                        ui,
                        "adv_audio_channels",
                        &mut settings.audio_channels,
                        &AUDIO_CHANNELS,
                        language,
                        audio_channels_label,
                    );
                    ui.checkbox(
                        &mut settings.multi_audio,
                        tr(language, "Многодорожечное аудио", "Multiple audio tracks"),
                    );
                    field_label(
                        ui,
                        "Нормализация громкости",
                        "Loudness normalization",
                        language,
                    );
                    combo(
                        ui,
                        "adv_loudnorm",
                        &mut settings.loudnorm,
                        &LoudnormMode::ALL,
                        language,
                        loudnorm_label,
                    );
                });
            },
        );
        if self.config.advanced != before {
            self.advanced_changed();
        }
        rect.height()
    }

    fn card_keys(
        &mut self,
        ui: &mut egui::Ui,
        min_height: f32,
        spreads: &mut [SpreadCtl; 6],
    ) -> f32 {
        let language = self.config.language;
        let order = self.config.key_order.clone();
        let mut keys = self.config.advanced.extra_keys.clone();
        let mut changed = false;
        let rect = card_frame(
            ui,
            tr(
                language,
                "FFMPEG ключи (дополнительно)",
                "Extra FFmpeg keys",
            ),
            min_height,
            &mut spreads[2],
            |ui| {
                // Checked keys jump to the top, like a picked entry used to.
                let mut rows: Vec<usize> = (0..order.len()).collect();
                rows.sort_by_key(|i| usize::from(!keys.iter().any(|k| k == order[*i].as_str())));
                for &row in &rows {
                    let key = order[row].as_str();
                    let description = key_description(key, language);
                    // Key on its own line, the explanation small right under it.
                    // The label tops out at two rows: a description too long for
                    // the card width ends in an ellipsis instead of stacking a
                    // third line, so every row stays one compact block.
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        key,
                        0.0,
                        egui::TextFormat::simple(FontId::proportional(13.5), TEXT),
                    );
                    let small = FontId::proportional(11.0);
                    job.append("\n", 0.0, egui::TextFormat::simple(small.clone(), MUTED));
                    job.append(&description, 0.0, egui::TextFormat::simple(small, MUTED));
                    job.wrap.max_rows = 2;
                    let mut checked = keys.iter().any(|k| k == key);
                    if ui.checkbox(&mut checked, job).changed() {
                        if checked {
                            keys.push(key.to_owned());
                        } else {
                            keys.retain(|k| k != key);
                        }
                        changed = true;
                    }
                }
                ui.add_space(4.0);
                // The whole picked set under the list, in small type and accent
                // colour so it stands apart from the muted explanations above.
                let summary = if keys.is_empty() {
                    tr(language, "Ключи не выбраны", "No keys picked")
                } else {
                    keys.join("    ")
                };
                let summary_color = if keys.is_empty() { MUTED } else { ACCENT };
                ui.label(RichText::new(summary).small().color(summary_color));
                ui.label(
                    RichText::new(tr(
                        language,
                        "ключи, которые уже дают другие опции, при кодировании не дублируются",
                        "keys that other options already set are not duplicated at encode time",
                    ))
                    .small()
                    .color(MUTED),
                );
            },
        );
        if changed {
            self.config.advanced.extra_keys = keys;
            self.advanced_changed();
        }
        rect.height()
    }

    fn card_output(
        &mut self,
        ui: &mut egui::Ui,
        min_height: f32,
        spreads: &mut [SpreadCtl; 6],
    ) -> f32 {
        let language = self.config.language;
        let before = self.config.advanced.clone();
        let settings = &mut self.config.advanced;
        let rect = card_frame(
            ui,
            tr(language, "Куда сохранять", "Where to save"),
            min_height,
            &mut spreads[4],
            |ui| {
                field_label(
                    ui,
                    "Папка сохранения (если пусто — в ту же папку)",
                    "Save folder (empty means the source folder)",
                    language,
                );
                // The row must not exceed the column: a guessed
                // `available_width() - 74.0` made it wider than the card and dragged
                // «Куда сохранять» out to the right (egui's right_to_left + TextEdit
                // grows the other way, so measure the button's galley instead and
                // give the field exactly what is left).
                let browse = tr(language, "Обзор…", "Browse…");
                let galley = ui.painter().layout_no_wrap(
                    browse.clone(),
                    egui::TextStyle::Button.resolve(ui.style()),
                    egui::Color32::PLACEHOLDER,
                );
                let reserve = galley.size().x
                    + 2.0 * ui.spacing().button_padding.x
                    + ui.spacing().item_spacing.x;
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut settings.save_folder)
                            .desired_width(ui.available_width() - reserve)
                            .hint_text(tr(language, "Та же папка", "Same folder")),
                    );
                    if ui
                        .add(egui::Button::new(browse))
                        .on_hover_text(tr(language, "Выбрать папку", "Pick a folder"))
                        .clicked()
                        && let Some(folder) = rfd::FileDialog::new().pick_folder()
                    {
                        settings.save_folder = folder.to_string_lossy().into_owned();
                    }
                });
                let postfix = settings.name_is_postfix;
                field_label(
                    ui,
                    if postfix {
                        "Постфикс к имени (если пусто и папка та же — добавится «compress»)"
                    } else {
                        "Префикс к имени (если пусто и папка та же — добавится «compress»)"
                    },
                    if postfix {
                        "Name postfix (empty and same folder adds «compress»)"
                    } else {
                        "Name prefix (empty and same folder adds «compress»)"
                    },
                    language,
                );
                // The field makes room on its right for the toggle that moves
                // the affix from before the name to after it (before the dot).
                ui.horizontal(|ui| {
                    let reserve = 210.0;
                    ui.add(
                        egui::TextEdit::singleline(&mut settings.name_prefix)
                            .desired_width((ui.available_width() - reserve).max(90.0))
                            .hint_text(tr(
                                language,
                                if postfix {
                                    "Без постфикса"
                                } else {
                                    "Без префикса"
                                },
                                if postfix { "No postfix" } else { "No prefix" },
                            )),
                    );
                    let mut postfix = settings.name_is_postfix;
                    let boxy = ui.add(egui::Checkbox::new(
                        &mut postfix,
                        RichText::new(tr(
                            language,
                            "постфикс вместо префикса",
                            "postfix instead of prefix",
                        ))
                        .small(),
                    ));
                    if boxy.changed() {
                        settings.name_is_postfix = postfix;
                    }
                });
            },
        );
        if self.config.advanced != before {
            self.advanced_changed();
        }
        rect.height()
    }

    fn card_presets(
        &mut self,
        ui: &mut egui::Ui,
        min_height: f32,
        spreads: &mut [SpreadCtl; 6],
    ) -> f32 {
        let language = self.config.language;
        let names: Vec<String> = self
            .config
            .presets
            .iter()
            .map(|preset| preset.name.clone())
            .collect();
        let draft_label = tr(language, "Черновик (не сохранён)", "Draft (unsaved)");
        let selected_text = if self.config.editing_preset.is_empty() {
            draft_label.clone()
        } else {
            self.config.editing_preset.clone()
        };
        let mut editing = self.config.editing_preset.clone();
        let mut picked: Option<String> = None;
        let rect = card_frame(
            ui,
            tr(
                language,
                "Пресеты (сохранение и редактирование)",
                "Presets (saving and editing)",
            ),
            min_height,
            &mut spreads[5],
            |ui| {
                egui::ComboBox::from_id_salt("adv_preset")
                    .selected_text(selected_text)
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for name in &names {
                            if ui
                                .selectable_value(&mut editing, name.clone(), name.clone())
                                .clicked()
                            {
                                picked = Some(name.clone());
                            }
                        }
                    });
                ui.add_space(4.0);
                // Wrapped: the RU button row was wider than the column and pushed
                // the card's right edge out; wrapping keeps it inside.
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("+")
                        .on_hover_text(tr(
                            language,
                            "Новый пресет из текущих настроек",
                            "New preset from the current draft",
                        ))
                        .clicked()
                    {
                        let name = self.next_preset_name();
                        self.name_dialog = NameDialog {
                            open: true,
                            mode: NameDialogMode::Create,
                            name,
                            target: String::new(),
                            error: None,
                            focused_once: false,
                        };
                    }
                    if ui
                        .button(tr(language, "Сохранить", "Save"))
                        .on_hover_text(tr(
                            language,
                            "Записать настройки в выбранный пресет",
                            "Write the draft into the chosen preset",
                        ))
                        .clicked()
                    {
                        self.save_draft_as_preset();
                    }
                    if ui
                        .add_enabled(
                            !self.config.editing_preset.is_empty(),
                            egui::Button::new(tr(language, "Переименовать", "Rename")),
                        )
                        .on_hover_text(tr(
                            language,
                            "Изменить имя выбранного пресета",
                            "Change the chosen preset's name",
                        ))
                        .clicked()
                    {
                        let target = self.config.editing_preset.clone();
                        self.name_dialog = NameDialog {
                            open: true,
                            mode: NameDialogMode::Rename,
                            name: target.clone(),
                            target,
                            error: None,
                            focused_once: false,
                        };
                    }
                    if ui
                        .add_enabled(
                            !self.config.editing_preset.is_empty(),
                            egui::Button::new(tr(language, "Удалить", "Delete"))
                                .fill(Color32::from_rgb(92, 34, 42)),
                        )
                        .clicked()
                    {
                        self.delete_current_preset();
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(tr(
                        language,
                        "Выберите пресет слева в «Пресет (выбор)», чтобы применять его при сжатии",
                        "Pick the preset on the left under \"Preset (choice)\" to apply it when compressing",
                    ))
                    .small()
                    .color(MUTED),
                );
            },
        );
        if let Some(name) = picked
            && let Some(preset) = self
                .config
                .presets
                .iter()
                .find(|preset| preset.name == name)
        {
            self.config.editing_preset = name;
            self.config.advanced = preset.settings.clone();
            save_config(&self.config);
        }
        rect.height()
    }

    fn next_preset_name(&self) -> String {
        let base = tr(self.config.language, "Пресет", "Preset");
        (1..)
            .map(|index| format!("{base} {index}"))
            .find(|name| {
                !self
                    .config
                    .presets
                    .iter()
                    .any(|preset| preset.name == *name)
            })
            .unwrap_or_else(|| format!("{base} {}", self.config.presets.len() + 1))
    }

    fn save_draft_as_preset(&mut self) {
        let settings = self.config.advanced.clone();
        if self.config.editing_preset.is_empty() {
            let name = self.next_preset_name();
            self.config.editing_preset = name.clone();
            self.config.presets.push(UserPreset { name, settings });
        } else if let Some(preset) = self
            .config
            .presets
            .iter_mut()
            .find(|preset| preset.name == self.config.editing_preset)
        {
            preset.settings = settings;
        }
        sort_presets(&mut self.config);
        save_config(&self.config);
        self.schedule_preview();
    }

    fn delete_current_preset(&mut self) {
        let name = self.config.editing_preset.clone();
        self.config.presets.retain(|preset| preset.name != name);
        self.config.editing_preset.clear();
        if self.config.left_preset == name {
            self.config.left_preset.clear();
        }
        save_config(&self.config);
        self.schedule_preview();
    }

    fn confirm_name_dialog(&mut self) {
        let language = self.config.language;
        let new_name = self.name_dialog.name.trim().to_owned();
        if new_name.is_empty() {
            self.name_dialog.error = Some(tr(
                language,
                "Имя не может быть пустым",
                "Name cannot be empty",
            ));
            return;
        }
        let target = self.name_dialog.target.clone();
        let duplicate = self.config.presets.iter().any(|preset| {
            preset.name == new_name
                && !(self.name_dialog.mode == NameDialogMode::Rename && preset.name == target)
        });
        if duplicate {
            self.name_dialog.error = Some(tr(
                language,
                "Такое имя уже занято",
                "That name is already taken",
            ));
            return;
        }
        match self.name_dialog.mode {
            NameDialogMode::Create => {
                self.config.editing_preset = new_name.clone();
                self.config.presets.push(UserPreset {
                    name: new_name,
                    settings: self.config.advanced.clone(),
                });
            }
            NameDialogMode::Rename => {
                if let Some(preset) = self
                    .config
                    .presets
                    .iter_mut()
                    .find(|preset| preset.name == target)
                {
                    preset.name = new_name.clone();
                }
                if self.config.editing_preset == target {
                    self.config.editing_preset = new_name.clone();
                }
                if self.config.left_preset == target {
                    self.config.left_preset = new_name.clone();
                    self.schedule_preview();
                }
            }
        }
        sort_presets(&mut self.config);
        save_config(&self.config);
        self.name_dialog.open = false;
    }

    fn draw_name_dialog(&mut self, ctx: &egui::Context) {
        if !self.name_dialog.open {
            return;
        }
        let language = self.config.language;
        let mode = self.name_dialog.mode;
        let title = match mode {
            NameDialogMode::Create => tr(language, "Новый пресет", "New preset"),
            NameDialogMode::Rename => tr(language, "Переименовать пресет", "Rename preset"),
        };
        let confirm_label = match mode {
            NameDialogMode::Create => tr(language, "Создать", "Create"),
            NameDialogMode::Rename => tr(language, "Переименовать", "Rename"),
        };
        let mut name = self.name_dialog.name.clone();
        let error = self.name_dialog.error.clone();
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new(title)
            .id(egui::Id::unique("name_dialog"))
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .title_bar(false)
            .movable(false)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut name)
                        .desired_width(280.0)
                        .hint_text(tr(language, "Имя пресета", "Preset name")),
                );
                if !self.name_dialog.focused_once {
                    edit.request_focus();
                    self.name_dialog.focused_once = true;
                }
                if let Some(error) = &error {
                    ui.label(RichText::new(error.as_str()).small().color(DANGER));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new(confirm_label.as_str()).strong())
                                .fill(ACCENT_DARK),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button(tr(language, "Отмена", "Cancel")).clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
            confirm = true;
        }
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        self.name_dialog.name = name;
        if confirm {
            self.confirm_name_dialog();
        }
        if cancel {
            self.name_dialog.open = false;
        }
    }

    /// Gate for the destructive «Перезаписать» tickbox: the source file is going to
    /// be replaced by the encode and cannot be recovered, so the row checkbox never
    /// flips on its own — this dialog decides instead. It offers an optional backup
    /// copy and an hour of not asking again.
    fn draw_overwrite_dialog(&mut self, ctx: &egui::Context) {
        let Some(task_id) = self.overwrite_confirm else {
            return;
        };
        let language = self.config.language;
        let source_name = self
            .config
            .tasks
            .iter()
            .find(|task| task.id == task_id)
            .and_then(|task| {
                task.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let mut backup = self.overwrite_confirm_backup;
        let mut no_ask = self.overwrite_confirm_no_ask;
        let response = egui::Modal::new(egui::Id::unique("overwrite_dialog"))
            .frame(
                egui::Frame::new()
                    .fill(CARD)
                    .corner_radius(12)
                    .stroke(Stroke::new(1.0, DANGER))
                    .inner_margin(Margin::same(16)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.label(
                    RichText::new(tr(
                        language,
                        "Внимание: исходный файл будет перезаписан конвертируемым \
                         файлом и его уже будет вернуть нельзя",
                        "Warning: the source file will be replaced by the converted \
                         file and cannot be recovered afterwards",
                    ))
                    .color(DANGER),
                );
                ui.label(RichText::new(source_name.as_str()).small().color(MUTED));
                ui.add_space(10.0);
                ui.checkbox(
                    &mut backup,
                    tr(
                        language,
                        "Поместить исходник в папку Backup",
                        "Move the original into a Backup folder",
                    ),
                );
                ui.add_space(12.0);
                let mut confirm = false;
                let mut cancel = false;
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr(language, "Подтвердить", "Confirm"))
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(DANGER),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button(tr(language, "Отменить", "Cancel")).clicked() {
                        cancel = true;
                    }
                });
                ui.add_space(6.0);
                ui.checkbox(
                    &mut no_ask,
                    RichText::new(tr(
                        language,
                        "не спрашивать в течение часа",
                        "do not ask again for an hour",
                    ))
                    .small()
                    .color(MUTED),
                );
                (confirm, cancel)
            });
        let (confirm, mut cancel) = response.inner;
        // A click on the backdrop or Escape counts as «Отменить».
        if response.should_close() {
            cancel = true;
        }
        self.overwrite_confirm_backup = backup;
        self.overwrite_confirm_no_ask = no_ask;
        if cancel {
            self.overwrite_confirm = None;
            return;
        }
        if confirm {
            if let Some(task) = self.config.tasks.iter_mut().find(|t| t.id == task_id) {
                task.overwrite = true;
                task.overwrite_backup = backup;
            }
            if no_ask {
                self.overwrite_no_ask_until = Some(Instant::now() + Duration::from_secs(3600));
            }
            save_config(&self.config);
            self.overwrite_confirm = None;
        }
    }

    fn draw_preview(&mut self, ui: &mut egui::Ui) {
        Frame::new()
            .fill(CARD)
            .corner_radius(16)
            .stroke(Stroke::new(1.0, Color32::from_rgb(37, 50, 70)))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_min_width(560.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr(
                            self.config.language,
                            "Сравнение качества",
                            "Quality comparison",
                        ))
                        .strong()
                        .size(16.0),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let layout_label = match self.compare_layout {
                            CompareLayout::Slider => "Slider → Compare",
                            CompareLayout::SideBySide => "Compare → Slider",
                        };
                        let layout_active = self.compare_layout == CompareLayout::SideBySide;
                        if Self::toggle_button(ui, layout_label, layout_active).clicked() {
                            self.compare_layout = match self.compare_layout {
                                CompareLayout::Slider => CompareLayout::SideBySide,
                                CompareLayout::SideBySide => CompareLayout::Slider,
                            };
                        }
                        ui.add_space(8.0);
                        let rendering = self.preview_loading
                            || self.preview_due.is_some()
                            || (self.media_mode == MediaMode::Video && self.clip_due.is_some());
                        if rendering {
                            let stop = egui::Button::new(
                                RichText::new(tr(
                                    self.config.language,
                                    "СТОП РЕНДЕР",
                                    "STOP RENDER",
                                ))
                                .strong()
                                .small()
                                .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(150, 45, 58))
                            .corner_radius(8);
                            if ui.add(stop).clicked() {
                                self.stop_preview_render();
                            }
                            ui.add(egui::Spinner::new().size(18.0));
                            ui.add_space(4.0);
                        }
                        let media_label = match self.media_mode {
                            MediaMode::Image => "Image → Video",
                            MediaMode::Video => "Video → Image",
                        };
                        let media_active = self.media_mode == MediaMode::Video;
                        let media_response = Self::toggle_button(ui, media_label, media_active);
                        if media_response.clicked() {
                            self.toggle_media_mode(ui.ctx());
                        }
                    });
                });
                ui.label(
                    RichText::new(tr(
                        self.config.language,
                        "Колесо — масштаб • ЛКМ — перемещение • тяните разделитель",
                        "Wheel to zoom • drag to pan • move the divider",
                    ))
                    .small()
                    .color(MUTED),
                );
                ui.add_space(8.0);
                self.paint_preview(ui);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if self.media_mode == MediaMode::Video && self.clip.is_some() {
                        let frame_count =
                            self.clip.as_ref().map(|clip| clip.frame_count).unwrap_or(1);
                        let fps = self.clip.as_ref().map(|clip| clip.fps).unwrap_or(30.0);
                        let at_end = self.clip_frame + 1 >= frame_count;
                        let label = if self.clip_playing {
                            tr(self.config.language, "ПАУЗА", "PAUSE")
                        } else if at_end {
                            tr(self.config.language, "ЗАНОВО", "REPLAY")
                        } else {
                            tr(self.config.language, "ИГРАТЬ", "PLAY")
                        };
                        if ui.button(RichText::new(label).strong().small()).clicked() {
                            if self.clip_playing {
                                self.clip_playing = false;
                            } else {
                                if at_end {
                                    self.clip_frame = 0;
                                    self.load_clip_frame(ui.ctx());
                                }
                                self.clip_playing = true;
                                self.clip_next_tick =
                                    Some(Instant::now() + Duration::from_secs_f64(1.0 / fps));
                            }
                        }
                    }
                    let info = if self.media_mode == MediaMode::Video {
                        match &self.clip {
                            Some(clip) => clip_time_label(clip, self.clip_frame),
                            None => "—".to_owned(),
                        }
                    } else {
                        frame_time_label(
                            self.preview_position,
                            self.preview_duration_seconds,
                            self.preview_fps,
                        )
                    };
                    let reserve = if self.media_mode == MediaMode::Video {
                        260.0
                    } else {
                        150.0
                    };
                    let slider_width = (ui.available_width() - reserve).max(160.0);
                    let slider = ui
                        .scope(|ui| {
                            ui.spacing_mut().slider_width = slider_width;
                            ui.add(
                                egui::Slider::new(&mut self.preview_position, 0.0..=1.0)
                                    .show_value(false),
                            )
                        })
                        .inner;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(info).monospace().color(TEXT));
                    });
                    if slider.changed() {
                        self.schedule_preview();
                    }
                });
                if let Some(error) = &self.preview_error {
                    ui.label(RichText::new(error).small().color(DANGER));
                }
            });
    }

    fn toggle_media_mode(&mut self, ctx: &egui::Context) {
        self.media_mode = match self.media_mode {
            MediaMode::Image => MediaMode::Video,
            MediaMode::Video => MediaMode::Image,
        };
        match self.media_mode {
            MediaMode::Image => {
                self.clip_playing = false;
                if self.original_texture.is_none()
                    || (self.pair_position - self.preview_position).abs() > 0.002
                {
                    self.schedule_preview();
                }
            }
            MediaMode::Video => {
                let fresh_fps = self
                    .clip
                    .as_ref()
                    .filter(|_| (self.clip_position - self.preview_position).abs() <= 0.002)
                    .map(|clip| clip.fps);
                if let Some(fps) = fresh_fps {
                    self.clip_frame = 0;
                    self.load_clip_frame(ctx);
                    self.clip_playing = true;
                    self.clip_next_tick = Some(Instant::now() + Duration::from_secs_f64(1.0 / fps));
                } else {
                    self.schedule_preview();
                }
            }
        }
    }

    fn paint_preview(&mut self, ui: &mut egui::Ui) {
        // Fit the preview into the space left on screen so a maximized window keeps the
        // slider (and scrollbar) at the bottom. In side-by-side mode two aspect-correct
        // halves must share the width, hence the doubled layout aspect.
        let aspect = self.preview_aspect;
        let gap = 6.0;
        let two_up = self.compare_layout == CompareLayout::SideBySide;
        let layout_aspect = if two_up { aspect * 2.0 } else { aspect };
        let horizontal_gap = if two_up { gap } else { 0.0 };
        let screen_bottom = ui
            .ctx()
            .input(|input| input.viewport().inner_rect)
            .map_or(ui.cursor().bottom() + 480.0, |rect| rect.bottom());
        // The outer ScrollArea shifts `cursor().top()` while the interface scrolls, which would
        // resize the picture mid-scroll (it looks like the preview zooms when the wheel is over
        // the interface). Anchor the picture to its unscrolled top: the anchor is only re-read
        // while the scroll offset is stable, so scrolling keeps the preview size fixed.
        let unscrolled_top = ui.cursor().top() + self.root_scroll_y;
        if self.preview_top_base == 0.0 || (self.root_scroll_prev - self.root_scroll_y).abs() < 0.01
        {
            self.preview_top_base = unscrolled_top;
        }
        self.root_scroll_prev = self.root_scroll_y;
        // Reserve enough below the picture for the transport row, the frame-rate status, a
        // possible error line and some free space, so the scrubber never sits flush against
        // the bottom edge of a maximized window.
        let max_height = (screen_bottom - self.preview_top_base - 172.0).max(220.0);
        let avail_width = ui.available_width().max(320.0);
        let width = avail_width.min(max_height * layout_aspect + horizontal_gap);
        let height = ((width - horizontal_gap) / layout_aspect).max(220.0);
        // The picture keeps its aspect ratio, so on wide screens it is narrower than the
        // card. Center it in the card instead of pinning it to the left edge.
        let start = ui.cursor().min;
        let rect = egui::Rect::from_min_size(
            egui::pos2(start.x + (avail_width - width) * 0.5, start.y),
            Vec2::new(width, height),
        );
        let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, 10.0, Color32::from_rgb(7, 11, 19));

        let texture_ids = match self.media_mode {
            MediaMode::Image => self
                .original_texture
                .as_ref()
                .zip(self.compressed_texture.as_ref())
                .map(|(original, compressed)| (original.id(), compressed.id())),
            MediaMode::Video => self
                .clip_original_texture
                .as_ref()
                .zip(self.clip_compressed_texture.as_ref())
                .map(|(original, compressed)| (original.id(), compressed.id())),
        };
        let Some((original_id, compressed_id)) = texture_ids else {
            let message = if self.preview_loading {
                if self.media_mode == MediaMode::Video {
                    tr(
                        self.config.language,
                        "Создаю видео-отрезок…",
                        "Creating video clip…",
                    )
                } else {
                    tr(
                        self.config.language,
                        "Создаю предпросмотр…",
                        "Creating preview…",
                    )
                }
            } else {
                tr(
                    self.config.language,
                    "Выберите видео для сравнения",
                    "Choose a video to compare",
                )
            };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                message,
                FontId::proportional(16.0),
                MUTED,
            );
            return;
        };

        // Zoom with the wheel only while the cursor is actually over the picture; anywhere
        // else in the window the wheel must keep scrolling the interface.
        if response.hovered() && response.contains_pointer() {
            let scroll = ui.input(|input| input.smooth_scroll_delta.y);
            if scroll.abs() > f32::EPSILON {
                self.preview_zoom = (self.preview_zoom * (scroll * 0.002).exp()).clamp(1.0, 8.0);
                ui.ctx()
                    .input_mut(|input| input.smooth_scroll_delta = Vec2::ZERO);
            }
        }

        if self.compare_layout == CompareLayout::Slider
            && response.drag_started_by(egui::PointerButton::Primary)
        {
            let split_x = rect.left() + rect.width() * self.compare_split;
            self.dragging_split = ui
                .input(|input| input.pointer.interact_pos())
                .is_some_and(|position| (position.x - split_x).abs() <= 14.0);
        }
        if response.dragged_by(egui::PointerButton::Primary) {
            if self.dragging_split {
                if let Some(position) = ui.input(|input| input.pointer.interact_pos()) {
                    self.compare_split =
                        ((position.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                }
            } else {
                let delta = ui.input(|input| input.pointer.delta());
                let visible = 1.0 / self.preview_zoom;
                self.preview_pan.x -= delta.x / rect.width() * visible;
                self.preview_pan.y -= delta.y / rect.height() * visible;
            }
        }
        if !ui.input(|input| input.pointer.primary_down()) {
            self.dragging_split = false;
        }

        let visible = 1.0 / self.preview_zoom;
        let limit = (1.0 - visible) * 0.5;
        self.preview_pan.x = self.preview_pan.x.clamp(-limit, limit);
        self.preview_pan.y = self.preview_pan.y.clamp(-limit, limit);
        let center = egui::pos2(0.5 + self.preview_pan.x, 0.5 + self.preview_pan.y);
        let uv = egui::Rect::from_center_size(center, Vec2::splat(visible));
        let original_label = tr(self.config.language, "ОРИГИНАЛ", "ORIGINAL");
        let compressed_label = tr(
            self.config.language,
            "ТЕКУЩИЕ НАСТРОЙКИ",
            "CURRENT SETTINGS",
        );

        match self.compare_layout {
            CompareLayout::Slider => {
                let split_x = rect.left() + rect.width() * self.compare_split;
                let uv_split = uv.left() + uv.width() * self.compare_split;
                let left_rect =
                    egui::Rect::from_min_max(rect.min, egui::pos2(split_x, rect.bottom()));
                let right_rect =
                    egui::Rect::from_min_max(egui::pos2(split_x, rect.top()), rect.max);
                let left_uv = egui::Rect::from_min_max(uv.min, egui::pos2(uv_split, uv.bottom()));
                let right_uv = egui::Rect::from_min_max(egui::pos2(uv_split, uv.top()), uv.max);
                painter.image(original_id, left_rect, left_uv, Color32::WHITE);
                painter.image(compressed_id, right_rect, right_uv, Color32::WHITE);

                painter.line_segment(
                    [
                        egui::pos2(split_x, rect.top()),
                        egui::pos2(split_x, rect.bottom()),
                    ],
                    Stroke::new(3.0, ACCENT),
                );
                painter.circle_filled(egui::pos2(split_x, rect.center().y), 13.0, ACCENT);
                painter.text(
                    egui::pos2(split_x, rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    "↔",
                    FontId::proportional(14.0),
                    BG,
                );
                painter.text(
                    rect.left_top() + Vec2::splat(10.0),
                    egui::Align2::LEFT_TOP,
                    original_label.as_str(),
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
                painter.text(
                    rect.right_top() + Vec2::new(-10.0, 10.0),
                    egui::Align2::RIGHT_TOP,
                    compressed_label.as_str(),
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
            }
            CompareLayout::SideBySide => {
                let half_width = (rect.width() - gap) * 0.5;
                let left_rect =
                    egui::Rect::from_min_size(rect.min, Vec2::new(half_width, rect.height()));
                let right_rect = egui::Rect::from_min_size(
                    rect.min + Vec2::new(half_width + gap, 0.0),
                    Vec2::new(half_width, rect.height()),
                );
                painter.rect_filled(left_rect, 6.0, Color32::from_rgb(7, 11, 19));
                painter.rect_filled(right_rect, 6.0, Color32::from_rgb(7, 11, 19));
                painter.image(original_id, left_rect, uv, Color32::WHITE);
                painter.image(compressed_id, right_rect, uv, Color32::WHITE);
                painter.text(
                    left_rect.left_top() + Vec2::splat(10.0),
                    egui::Align2::LEFT_TOP,
                    original_label.as_str(),
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
                painter.text(
                    right_rect.right_top() + Vec2::new(-10.0, 10.0),
                    egui::Align2::RIGHT_TOP,
                    compressed_label.as_str(),
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
            }
        }
        if self.preview_loading {
            painter.rect_filled(
                egui::Rect::from_min_size(
                    rect.left_bottom() - Vec2::new(0.0, 28.0),
                    Vec2::new(190.0, 28.0),
                ),
                0.0,
                Color32::from_black_alpha(180),
            );
            painter.text(
                rect.left_bottom() + Vec2::new(10.0, -8.0),
                egui::Align2::LEFT_BOTTOM,
                tr(
                    self.config.language,
                    "Обновляю предпросмотр…",
                    "Updating preview…",
                ),
                FontId::proportional(12.0),
                TEXT,
            );
        }
    }

    fn poll_clip(&mut self, ctx: &egui::Context) {
        self.pump_clip_decode(ctx);
        let results = self
            .clip_receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for result in results {
            match result {
                Ok(clip) if clip.request_id == self.clip_request_id => {
                    self.clip_decode = None;
                    if let Some(old) = self.clip.replace(clip) {
                        let _ = fs::remove_dir_all(&old.original_dir);
                        let _ = fs::remove_dir_all(&old.compressed_dir);
                    }
                    self.clip_frame = 0;
                    self.load_clip_frame(ctx);
                    self.preview_loading = false;
                    self.preview_error = None;
                    let fps = self.clip.as_ref().map(|clip| clip.fps).unwrap_or(30.0);
                    self.clip_playing = true;
                    self.clip_next_tick = Some(Instant::now() + Duration::from_secs_f64(1.0 / fps));
                }
                Ok(_) => {}
                Err(error) => {
                    if error == compressor::PREVIEW_CANCELLED {
                        continue;
                    }
                    self.preview_loading = false;
                    self.preview_error = Some(error);
                    self.clip_playing = false;
                }
            }
        }
        if self.preview_loading || self.clip_due.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// Ask for the current clip frame to be shown. The JPEG pair is decoded on a
    /// worker thread (a 1920 px pair costs ~18 ms — too much for the main thread at
    /// 30 fps); `pump_clip_decode` installs the textures when it lands.
    fn load_clip_frame(&mut self, ctx: &egui::Context) {
        let stale = self
            .clip_decode
            .as_ref()
            .is_some_and(|(frame, _)| *frame != self.clip_frame);
        if stale {
            self.clip_decode = None;
        }
        if self.clip_decode.is_none() {
            self.spawn_clip_decode(ctx, self.clip_frame);
        }
    }

    /// Queue a background decode of both sides of `frame` (file numbers are 1-based).
    fn spawn_clip_decode(&mut self, ctx: &egui::Context, frame: usize) {
        let Some(clip) = &self.clip else { return };
        let file = format!("frame_{:04}.jpg", frame + 1);
        let original = clip.original_dir.join(&file);
        let compressed = clip.compressed_dir.join(&file);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let pair = (load_jpeg(&original), load_jpeg(&compressed));
            let _ = sender.send(pair);
        });
        self.clip_decode = Some((frame, receiver));
        ctx.request_repaint_after(Duration::from_millis(15));
    }

    /// Install a finished background decode; while playing, immediately queue the
    /// next frame so the 30 fps ticks never wait on the decoder.
    fn pump_clip_decode(&mut self, ctx: &egui::Context) {
        let received = match self
            .clip_decode
            .as_ref()
            .map(|(_, receiver)| receiver.try_recv())
        {
            None => return,
            Some(Ok(pair)) => Some(pair),
            Some(Err(mpsc::TryRecvError::Empty)) => {
                ctx.request_repaint_after(Duration::from_millis(15));
                None
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.clip_decode = None;
                None
            }
        };
        let Some((original, compressed)) = received else {
            return;
        };
        let Some((frame, _)) = self.clip_decode.take() else {
            return;
        };
        if frame != self.clip_frame {
            return;
        }
        if let Some(image) = original {
            self.preview_aspect = image.width() as f32 / image.height().max(1) as f32;
            set_or_load_texture(&mut self.clip_original_texture, ctx, "clip-original", image);
        }
        if let Some(image) = compressed {
            set_or_load_texture(
                &mut self.clip_compressed_texture,
                ctx,
                "clip-compressed",
                image,
            );
        }
        if self.clip_playing
            && let Some(clip) = &self.clip
            && clip.frame_count > 1
        {
            let next = (frame + 1) % clip.frame_count;
            self.spawn_clip_decode(ctx, next);
        }
    }

    fn tick_clip_playback(&mut self, ctx: &egui::Context) {
        if self.media_mode != MediaMode::Video || !self.clip_playing {
            return;
        }
        let (fps, frame_count) = match &self.clip {
            Some(clip) => (clip.fps, clip.frame_count),
            None => {
                self.clip_playing = false;
                return;
            }
        };
        let step = Duration::from_secs_f64(1.0 / fps);
        if frame_count == 0 {
            self.clip_playing = false;
            return;
        }
        let now = Instant::now();
        let mut next = self.clip_next_tick.unwrap_or(now + step);
        while self.clip_playing && now >= next {
            self.clip_frame = (self.clip_frame + 1) % frame_count;
            self.load_clip_frame(ctx);
            next += step;
        }
        self.clip_next_tick = Some(next);
        if self.clip_playing {
            let delay = next
                .saturating_duration_since(Instant::now())
                .min(step)
                .max(Duration::from_millis(4));
            ctx.request_repaint_after(delay);
        }
    }
}

fn load_jpeg(path: &Path) -> Option<egui::ColorImage> {
    let image = image::open(path).ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        image.as_raw(),
    ))
}

fn set_or_load_texture(
    slot: &mut Option<TextureHandle>,
    ctx: &egui::Context,
    name: &str,
    image: egui::ColorImage,
) {
    match slot {
        Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
        None => {
            *slot = Some(ctx.load_texture(name, image, egui::TextureOptions::LINEAR));
        }
    }
}

fn clip_time_label(clip: &VideoClip, frame: usize) -> String {
    let fps = clip.fps.max(1.0);
    let seconds = clip.start_seconds + frame as f64 / fps;
    let absolute_frame = (clip.start_seconds * fps).round() as u64 + frame as u64;
    let whole_seconds = seconds.floor() as u64;
    format!(
        "{absolute_frame} / {:02}:{:02}:{:02}",
        whole_seconds / 3_600,
        whole_seconds / 60 % 60,
        whole_seconds % 60
    )
}

fn metadata_line(input: &str, info: &FileProbe, language: Language) -> String {
    let container = Path::new(input.trim())
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_lowercase())
        .unwrap_or_else(|| "?".to_owned());
    let mut parts = vec![
        container,
        format!("{} x {}", info.width, info.height),
        format!("{} fps", pretty_number(info.fps, language)),
    ];
    if info.duration_seconds > 0.0 {
        let mb_per_second = info.size_bytes as f64 * 8.0 / info.duration_seconds / 1_000_000.0;
        parts.push(format!("{} Mb/s", pretty_number(mb_per_second, language)));
    }
    parts.push(format_size(info.size_bytes, language));
    match info.audio_hz {
        Some(hz) => parts.push(format!(
            "{} kHz",
            pretty_number(hz as f64 / 1000.0, language)
        )),
        None => parts.push(tr(language, "аудио нет", "audio none")),
    }
    parts.join(" - ")
}

fn pretty_number(value: f64, language: Language) -> String {
    let mut text = format!("{value:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if language == Language::Ru {
        text.replace('.', ",")
    } else {
        text
    }
}

fn format_size(bytes: u64, language: Language) -> String {
    let units = if language == Language::Ru {
        ["Б", "КБ", "МБ", "ГБ", "ТБ"]
    } else {
        ["B", "KB", "MB", "GB", "TB"]
    };
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", units[0])
    } else {
        format!("{} {}", pretty_number(value, language), units[unit])
    }
}

impl eframe::App for VideoCompressorApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Keep the window's geometry current in memory every frame (cheap, no disk
        // I/O) so any ordinary config save persists it too, and write config.json
        // one last time on the close frame — the next launch reopens the window
        // exactly where the user left it.
        if let Some(rect) = remembered_window_geometry(ui.ctx())
            && self.config.window != Some(rect)
        {
            self.config.window = Some(rect);
        }
        if ui.ctx().input(|i| i.viewport().close_requested()) {
            save_config(&self.config);
        }

        self.poll_worker(ui.ctx());
        self.poll_probe(ui.ctx());
        self.poll_preview(ui.ctx());
        self.poll_size_probe(ui.ctx());
        self.poll_clip(ui.ctx());
        self.poll_player(ui.ctx());
        self.poll_batch_worker(ui.ctx());
        self.poll_task_probes(ui.ctx());
        self.start_scheduled_probe();
        self.start_scheduled_preview();
        self.start_scheduled_size_probe();
        self.start_scheduled_task_probes();
        self.tick_clip_playback(ui.ctx());
        self.tick_player(ui.ctx());

        let dropped = ui.ctx().input(|input| input.raw.dropped_files.clone());
        if !dropped.is_empty() {
            let paths: Vec<PathBuf> = dropped.iter().map(|file| file.path().to_owned()).collect();
            // The drop position decides: the left column edits the single file,
            // the right side feeds the «Задачи» queue.
            let over_left = self.cursor_over_left_column(ui.ctx());
            if self.side_tab == SideTab::Batch && !over_left {
                self.add_task_files(&paths);
            } else if !self.running
                && let Some(path) = paths.into_iter().next()
                && path.is_file()
            {
                self.set_input(path);
            }
        }

        let root_scroll_id = ui.make_persistent_id("root_scroll");
        egui::ScrollArea::vertical()
            .hscroll(true)
            .auto_shrink([false, false])
            .id_salt("root_scroll")
            .show(ui, |ui| {
                let root_scroll = egui::scroll_area::State::load(ui.ctx(), root_scroll_id)
                    .map_or(Vec2::ZERO, |state| state.clamped_offset());
                self.root_scroll_y = root_scroll.y;
                // A fixed editor canvas plus horizontal scrolling lets Windows accept its
                // DPI-adjusted monitor-sized rectangle instead of fighting a huge native
                // minimum during a cross-monitor drag.
                let content_width = ui.available_width().max(EDITOR_MIN_WIDTH);
                ui.set_width(content_width);
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(22, 12))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(tr(
                                    self.config.language,
                                    "Компрессор видео",
                                    "Video Compressor",
                                ))
                                .font(FontId::proportional(24.0))
                                .color(TEXT)
                                .strong(),
                            );
                            ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                                self.language_button(ui);
                            });
                        });

                        ui.add_space(12.0);
                        ui.horizontal_top(|ui| {
                            let left_column = ui.vertical(|ui| {
                                ui.set_width(410.0);
                                self.draw_controls(ui);
                            });
                            self.left_column_rect = Some(left_column.response.rect);
                            ui.add_space(10.0);
                            self.draw_side_tabs(ui);
                            ui.add_space(10.0);
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                match self.side_tab {
                                    SideTab::Compare => self.draw_preview(ui),
                                    SideTab::Advanced => self.draw_advanced(ui),
                                    SideTab::Batch => self.draw_batch(ui),
                                }
                            });
                        });
                    });
            });

        self.draw_name_dialog(ui.ctx());
        self.draw_overwrite_dialog(ui.ctx());
        self.draw_player_fullscreen(ui);
    }
}

fn frame_time_label(position: f32, duration_seconds: f64, fps: f64) -> String {
    let latest = (duration_seconds - 0.05).max(0.0);
    let seconds = (duration_seconds * f64::from(position.clamp(0.0, 1.0))).min(latest);
    let frame = (seconds * fps.max(0.0)).floor() as u64;
    let total_seconds = seconds.floor() as u64;
    format!(
        "{frame} / {:02}:{:02}:{:02}",
        total_seconds / 3_600,
        total_seconds / 60 % 60,
        total_seconds % 60
    )
}

fn timeline_time(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}",
        total / 3_600,
        total / 60 % 60,
        total % 60
    )
}

fn trim_time_labels_are_close(start_x: f32, end_x: f32) -> bool {
    end_x - start_x < 100.0
}

fn selected_trim(duration: f64, start: f64, end: f64) -> Option<(f64, f64)> {
    if duration <= 0.05 {
        return None;
    }
    let start = start.clamp(0.0, duration);
    let end = end.clamp(0.0, duration);
    (end - start > 0.05 && (start > 0.005 || end + 0.005 < duration)).then_some((start, end))
}

fn resolution_label(resolution: Resolution, language: Language) -> String {
    match resolution.size() {
        Some(size) => size.to_owned(),
        None => tr(language, "Исходное", "Original"),
    }
}

const FPS_OPTIONS: [u32; 5] = [0, 24, 30, 50, 60];
const GOP_OPTIONS: [u32; 4] = [0, 1, 2, 5];
const AUDIO_BITRATES: [u32; 9] = [0, 96, 128, 160, 192, 256, 320, 384, 448];
const AUDIO_CHANNELS: [u32; 3] = [0, 2, 6];

// Returns the card's real outer rect so the grid measures exact rects instead of
// cursor movement (a cursor diff would include the layout's trailing item spacing
// and stretch the card a little more every frame).
// Card chrome: the inner padding on every side and the border line. `card_frame`
// subtracts exactly this overhead in its stretch math.
const CARD_INNER: i8 = 14;
const CARD_STROKE: f32 = 1.0;
// Per-field extra height a stretched card may add when spreading its deficit over
// the gaps between fields; beyond this the remainder stays as bottom padding.
const CARD_SPREAD_CAP: f32 = 18.0;

// The stretch state of one card: the extra item_spacing.y it currently applies,
// plus the two last (spread, content-height) samples. Content height is exactly
// linear in the spread (every spacing gap contributes it once), so one sample pair
// calibrates how many gaps the card really has — the controller then jumps to the
// exact fixed point instead of creeping toward it. A creeping integrator changes
// sub-pixel gap sizes on every repaint, which is what made card text and combo
// boxes appear to jitter with no user input at all.
#[derive(Clone, Copy, Default)]
struct SpreadCtl {
    spread: f32,
    prev_spread: f32,
    prev_content: f32,
}

fn card_frame(
    ui: &mut egui::Ui,
    title: String,
    min_height: f32,
    spread: &mut SpreadCtl,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::Rect {
    // egui's frame response rect = content + inner margins on both sides + the stroke
    // on both sides (see Prepared::outer_rect). The stretch math must subtract exactly
    // that overhead, or every frame adds a constant and the cards grow without bound.
    const STROKE: f32 = CARD_STROKE;
    let overhead = 2.0 * CARD_INNER as f32 + 2.0 * STROKE;
    // The frame rect follows its content min_rect, NOT the column: ComboBoxes and
    // TextEdits sized to `available_width()` make every card a slightly different
    // width, and the column's right edge turns ragged. The column sets a uniform
    // width, so size the content area to that width right away — then all inner
    // widgets measure against the same width and every card shares the column's
    // exact left and right edges.
    let column_width = ui.available_width();
    let inner_width = (column_width - overhead).max(0.0);
    let response = Frame::new()
        .fill(CARD)
        .corner_radius(16)
        .stroke(Stroke::new(STROKE, Color32::from_rgb(37, 50, 70)))
        .inner_margin(Margin::same(CARD_INNER))
        .show(ui, |ui| {
            // Zero-height allocation stretches the content min_rect to the full
            // column width, so even a narrow card's outer rect is exactly the
            // column width. Widgets must not overflow it: anything wider than the
            // column (see «Куда сохранять»'s row) would widen the card again.
            ui.allocate_space(egui::vec2(inner_width, 0.0));
            // A stretched card parks its extra height under the last field as a dead
            // strip. Widen the gaps between the fields by `spread` px each instead —
            // the field labels drift a hair from their fields, which reads as airier
            // padding rather than emptiness at the bottom.
            if spread.spread > 0.0 {
                ui.spacing_mut().item_spacing.y += spread.spread;
            }
            ui.label(RichText::new(title).strong().size(15.0));
            ui.add_space(6.0);
            add(ui);
            // Stretch the content area so the card reaches the grid row height and the
            // tile horizontals line up across the two columns. The layout inserts one
            // item_spacing before this trailing space, so it must be subtracted too.
            let spacing = ui.spacing().item_spacing.y;
            let target = min_height - overhead;
            let content = ui.min_rect().height();
            let deficit = target - content - spacing;
            if deficit > 0.0 {
                ui.add_space(deficit);
            }
            // Solve the next frame's spread exactly. Content height responds to the
            // spread linearly with slope g = the card's true gap count, but deficit
            // shrinks faster — the trailing item_spacing it subtracts carries the
            // spread too, so d(deficit)/d(spread) = -(g+1). Calibrating g from the
            // last spread change and stepping deficit-1 over g+1 lands on the fixed
            // point (deficit = 1px reserved so the trailing stretch still fires) in
            // one frame; dividing by g instead under-corrects and oscillates with
            // gain −1/2, crossing the deficit>0 boundary — that is the pixel
            // pulsation this whole controller exists to kill. The hard settle below
            // then freezes the float and repaints move nothing.
            // Until the first calibration, a conservative fixed step creeps toward
            // the fixed point instead.
            if min_height > 0.0 {
                let calibrated = (spread.spread - spread.prev_spread).abs() > 1e-3;
                let slope = if calibrated {
                    ((content - spread.prev_content) / (spread.spread - spread.prev_spread))
                        .clamp(1.0, 100.0)
                } else {
                    0.0
                };
                spread.prev_spread = spread.spread;
                spread.prev_content = content;
                // Uncalibrated frames step by a divisor larger than half of any
                // possible true g+1, so the creep converges monotonically; the
                // next frame calibrates and jumps exactly.
                let step = (deficit - 1.0) / if slope > 0.0 { slope + 1.0 } else { 64.0 };
                let next = (spread.spread + step).clamp(0.0, CARD_SPREAD_CAP);
                spread.spread = if (next - spread.spread).abs() < 0.02 {
                    spread.spread
                } else {
                    next
                };
            }
        })
        .response;
    response.rect
}

fn field_label(ui: &mut egui::Ui, ru: &str, en: &str, language: Language) {
    ui.label(RichText::new(tr(language, ru, en)).color(MUTED));
}

fn combo<T>(
    ui: &mut egui::Ui,
    id: &'static str,
    current: &mut T,
    items: &[T],
    language: Language,
    label: fn(T, Language) -> String,
) where
    T: Copy + PartialEq,
{
    egui::ComboBox::from_id_salt(id)
        .selected_text(label(*current, language))
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            for item in items {
                ui.selectable_value(current, *item, label(*item, language));
            }
        });
}

fn speed_class_label(speed: EncoderSpeed, language: Language) -> String {
    match speed.value() {
        None => tr(language, "Авто", "Auto"),
        Some(value) => value.to_string(),
    }
}

fn container_label(container: Container, _language: Language) -> String {
    match container {
        Container::Mp4 => "MP4".to_owned(),
        Container::Mkv => "MKV".to_owned(),
        Container::Mov => "MOV".to_owned(),
        Container::Webm => "WEBM".to_owned(),
    }
}

fn codec_label(codec: VideoCodec, language: Language) -> String {
    // The standard name plus the encoder behind it — the CRF scale and quality are the
    // encoder's, not the standard's, so the user must see which encoder they pick.
    match codec {
        VideoCodec::H264 => "H.264 (x264)".to_owned(),
        VideoCodec::H265 => "H.265 / HEVC (x265)".to_owned(),
        VideoCodec::Av1 => "AV1 (SVT-AV1)".to_owned(),
        VideoCodec::Av1Aom => "AV1 (aom)".to_owned(),
        VideoCodec::Vp9 => "VP9 (libvpx)".to_owned(),
        // The editing codecs: what matters to the user is who owns the format and
        // that it is the intermediate codec for an editor's timeline, not the encoder id.
        VideoCodec::ProRes => {
            tr(language, "ProRes (для монтажа)", "ProRes (for editing)").to_owned()
        }
        VideoCodec::Dnxhr => tr(language, "DNxHR (для монтажа)", "DNxHR (for editing)").to_owned(),
    }
}

fn rate_mode_label(mode: RateMode, language: Language) -> String {
    match mode {
        RateMode::Crf => tr(
            language,
            "CRF (постоянное качество)",
            "CRF (constant quality)",
        ),
        RateMode::Cq => tr(
            language,
            "CQ (аппаратное качество)",
            "CQ (hardware quality)",
        ),
        RateMode::Vbr => tr(language, "VBR (средний битрейт)", "VBR (average bitrate)"),
        RateMode::Cbr => tr(
            language,
            "CBR (постоянный битрейт)",
            "CBR (constant bitrate)",
        ),
    }
}

fn pixel_format_label(format: PixelFormat, language: Language) -> String {
    match format {
        PixelFormat::Source => tr(language, "Исходное", "Source"),
        PixelFormat::Yuv420P => "YUV 4:2:0 (8 бит)".to_owned(),
        PixelFormat::Yuv420P10 => "YUV 4:2:0 (10 бит)".to_owned(),
        PixelFormat::Yuv422P => "YUV 4:2:2".to_owned(),
        PixelFormat::Yuv444P => "YUV 4:4:4".to_owned(),
    }
}

fn hwaccel_label(hwaccel: HwAccel, language: Language) -> String {
    match hwaccel {
        HwAccel::Off => tr(language, "Выключено", "Off"),
        HwAccel::Nvenc => "NVIDIA NVENC".to_owned(),
        HwAccel::Amf => "AMD AMF".to_owned(),
        HwAccel::Qsv => "Intel QSV".to_owned(),
    }
}

fn audio_codec_label(codec: AudioCodec, language: Language) -> String {
    match codec {
        AudioCodec::Aac => "AAC".to_owned(),
        AudioCodec::Opus => "Opus".to_owned(),
        AudioCodec::Mp3 => "MP3".to_owned(),
        AudioCodec::Copy => tr(language, "Без изменений", "Copy (no re-encode)"),
    }
}

fn loudnorm_label(mode: LoudnormMode, language: Language) -> String {
    match mode {
        LoudnormMode::Off => tr(language, "Нет", "None"),
        LoudnormMode::Single => tr(language, "1 проход", "1 pass"),
        LoudnormMode::Double => tr(language, "2 прохода", "2 passes"),
    }
}

fn fps_label(fps: u32, language: Language) -> String {
    if fps == 0 {
        tr(language, "Исходная", "Source")
    } else {
        format!("{fps}")
    }
}

fn gop_label(seconds: u32, language: Language) -> String {
    if seconds == 0 {
        tr(language, "Авто", "Auto")
    } else {
        tr(language, &format!("{seconds} сек"), &format!("{seconds} s"))
    }
}

fn audio_bitrate_label(bitrate: u32, language: Language) -> String {
    if bitrate == 0 {
        tr(language, "По умолчанию", "Default")
    } else {
        format!("{bitrate} кбит/с")
    }
}

fn audio_channels_label(channels: u32, language: Language) -> String {
    match channels {
        0 => tr(language, "Как в исходнике", "Same as source"),
        2 => tr(language, "Стерео", "Stereo"),
        6 => "5.1".to_owned(),
        other => other.to_string(),
    }
}

fn key_description(key: &str, language: Language) -> String {
    FFMPEG_KEYS
        .iter()
        .find(|(known, _, _)| *known == key)
        .map(|(_, ru, en)| tr(language, ru, en))
        .unwrap_or_default()
}

/// True for the video extensions the app accepts (same list as the file dialog).
fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" | "wmv" | "flv"
            )
        })
}

/// The folder name shown in the «Путь» column (the video's containing folder).
fn task_folder_text(task: &TaskItem, language: Language) -> String {
    task.path
        .parent()
        .and_then(|dir| dir.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| tr(language, "корень", "root"))
}

/// Status text and colour for a task row: grey = untouched, green = done (with the
/// preset name on a second line when one was used), orange = currently encoding.
/// The three «Информация» column lines: resolution + fps, bitrate + size, and the
/// duration (the kept section when the task came in trimmed). Missing facts render
/// as empty lines — the row stays three lines tall regardless.
fn task_info_lines(task: &TaskItem, language: Language) -> [String; 3] {
    let line1 = if task.width > 0 && task.height > 0 && task.fps > 0.0 {
        format!(
            "{} x {} - {} fps",
            task.width,
            task.height,
            pretty_number(task.fps, language)
        )
    } else {
        String::new()
    };
    let full = task.duration_seconds.unwrap_or(0.0);
    let line2 = if task.size_bytes > 0 && full > 0.0 {
        let mb_per_second = task.size_bytes as f64 * 8.0 / full / 1_000_000.0;
        format!(
            "{} Mb/s - {}",
            pretty_number(mb_per_second, language),
            format_size(task.size_bytes, language)
        )
    } else if task.size_bytes > 0 {
        format_size(task.size_bytes, language)
    } else {
        String::new()
    };
    let kept = task.trim.map(|(start, end)| (end - start).max(0.0));
    let shown = kept.unwrap_or(full);
    let line3 = if shown > 0.0 {
        timeline_time(shown)
    } else {
        String::new()
    };
    [line1, line2, line3]
}

fn task_status_parts(status: &TaskStatus, language: Language) -> (String, Color32) {
    match status {
        TaskStatus::NotCompressed => (tr(language, "не сжат", "not compressed"), MUTED),
        TaskStatus::InProgress => (tr(language, "В процессе", "In progress"), TRIM_ORANGE),
        TaskStatus::Compressed { preset } => {
            let base = tr(language, "сжат", "compressed");
            let text = if preset.is_empty() {
                base
            } else {
                format!("{base}\n{preset}")
            };
            (text, ACCENT)
        }
    }
}

fn tr(language: Language, ru: &str, en: &str) -> String {
    match language {
        Language::Ru => ru.to_owned(),
        Language::En => en.to_owned(),
    }
}

/// Display name of a task row's preset: the preset's own name, or «Custom» for
/// the empty name that means «follow the left column».
fn task_preset_label(preset: &str, language: Language) -> String {
    if preset.is_empty() {
        tr(language, "Custom", "Custom")
    } else {
        preset.to_owned()
    }
}

/// After an «overwrite» task encodes successfully its output replaces the source:
/// the original keeps its exact name, the prefixed output file disappears. When
/// `backup` is set the original is first moved into a «Backup» folder next to it
/// (with a free name), otherwise it is removed outright — the point of the flow is
/// that the file cannot be recovered. Any step failing stops the swap and reports
/// why; the compressed file is left where the encode put it so nothing is lost.
fn finalize_overwrite(
    source: &Path,
    encoded: &Path,
    backup: bool,
    language: Language,
) -> Result<(), String> {
    if backup {
        let dir = source.parent().unwrap_or_else(|| Path::new("."));
        let backup_dir = dir.join("Backup");
        fs::create_dir_all(&backup_dir).map_err(|error| {
            tr(
                language,
                &format!("Не удалось создать папку Backup: {error}"),
                &format!("Could not create the Backup folder: {error}"),
            )
        })?;
        let file_name = source
            .file_name()
            .ok_or_else(|| tr(language, "У исходника нет имени", "The source has no name"))?;
        let mut target = backup_dir.join(file_name);
        if target.exists() {
            let stem = Path::new(file_name)
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("source");
            let extension = Path::new(file_name)
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| format!(".{value}"))
                .unwrap_or_default();
            let mut moved = false;
            for suffix in 2..=9_999 {
                let candidate = backup_dir.join(format!("{stem}-{suffix}{extension}"));
                if !candidate.exists() {
                    target = candidate;
                    moved = true;
                    break;
                }
            }
            if !moved {
                return Err(tr(
                    language,
                    "В папке Backup нет свободного имени",
                    "No free name in the Backup folder",
                ));
            }
        }
        fs::rename(source, &target).map_err(|error| {
            tr(
                language,
                &format!("Не удалось переместить исходник в Backup: {error}"),
                &format!("Could not move the source into Backup: {error}"),
            )
        })?;
    }
    // With or without a backup the original name must be free before the new file
    // takes it. When there is no backup this deletes the source for good.
    if source.exists() {
        fs::remove_file(source).map_err(|error| {
            tr(
                language,
                &format!("Не удалось удалить исходник: {error}"),
                &format!("Could not delete the source: {error}"),
            )
        })?;
    }
    fs::rename(encoded, source).map_err(|error| {
        tr(
            language,
            &format!("Не удалось поставить сжатый файл на место исходника: {error}"),
            &format!("Could not put the compressed file in the source's place: {error}"),
        )
    })?;
    Ok(())
}

fn executable_directory() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

fn find_sibling_tool(name: &str) -> Option<PathBuf> {
    let sibling = executable_directory()?.join(name);
    sibling.is_file().then_some(sibling)
}

fn config_path() -> Option<PathBuf> {
    executable_directory().map(|path| path.join("config.json"))
}

/// The remembered window geometry usable straight away at window creation, or None
/// on a first run / unreadable config / a remembered size below the hard minimum
/// (a stale value from a shrunk window must not defeat MIN_INNER_SIZE).
pub fn saved_window() -> Option<[f32; 4]> {
    let path = config_path()?;
    let json = fs::read_to_string(path).ok()?;
    let config: Config = serde_json::from_str(&json).ok()?;
    let rect @ [_, _, w, h] = config.window?;
    (w >= MIN_INNER_SIZE[0] && h >= MIN_INNER_SIZE[1]).then_some(rect)
}

/// The live main-window geometry in the config storage format (see Config::window).
/// None while the window is maximized or minimized, so those states never overwrite
/// the last normal geometry the user actually chose.
fn remembered_window_geometry(ctx: &egui::Context) -> Option<[f32; 4]> {
    ctx.input(|i| {
        let vp = i.viewport();
        if vp.maximized.unwrap_or(false) || vp.minimized.unwrap_or(false) {
            return None;
        }
        let outer = vp.outer_rect?;
        let inner = vp.inner_rect?;
        if inner.width() < MIN_INNER_SIZE[0] || inner.height() < MIN_INNER_SIZE[1] {
            return None;
        }
        Some([outer.min.x, outer.min.y, inner.width(), inner.height()])
    })
}

/// Built-in tier presets are seeded up to this release of the lineup.
/// v2 adds the ProRes and DNxHR editing-codec tiers; v3 pulls their Low tier back
/// out — a proxy-grade profile wastes what an intermediate codec is for.
const PRESET_SEED_VERSION: u32 = 3;

/// The preset list is kept ordered by name (case-insensitive, so Cyrillic and
/// Latin sort as the user reads them) everywhere it is mutated — the left
/// «Пресет (выбор)» picker, the editor combo and the task column all read it
/// in this order regardless of the order presets were created in.
fn sort_presets(config: &mut Config) {
    config.presets.sort_by_key(|a| a.name.to_lowercase());
}

fn load_config() -> Config {
    let mut config: Config = config_path()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    // Seed the researched built-in tiers (Low / Normal / Мастер per encoder); a
    // release that ships presets for a new codec bumps PRESET_SEED_VERSION, so an
    // existing config picks exactly those up without waiting for a fresh start.
    // From then on the user may rename, edit or delete them freely.
    let mut changed = add_missing_key_order(&mut config);
    if !config.presets_seeded || config.presets_seed_version < PRESET_SEED_VERSION {
        // v2 briefly shipped a Low tier for the editing codecs; it is out of the
        // lineup in v3, so drop the stale copies a v2 seed may have written.
        config
            .presets
            .retain(|preset| !matches!(preset.name.as_str(), "ProRes · Low" | "DNxHR · Low"));
        for (name, settings) in compressor::built_in_presets() {
            if !config.presets.iter().any(|preset| preset.name == name) {
                config.presets.push(UserPreset { name, settings });
            }
        }
        config.presets_seeded = true;
        config.presets_seed_version = PRESET_SEED_VERSION;
        changed = true;
    }
    // Configs saved before presets were ordered hold them in creation order.
    sort_presets(&mut config);
    if changed {
        save_config(&config);
    }
    config
}

fn save_config(config: &Config) {
    let Some(path) = config_path() else { return };
    let Ok(json) = serde_json::to_string_pretty(config) else {
        return;
    };
    let _ = fs::write(path, json);
}

struct CommandExt;

/// Native file drops carry no position; `GetCursorPos` on the frame right after
/// the drop still reports the point where the mouse button was released.
#[cfg(target_os = "windows")]
#[repr(C)]
struct WinPoint {
    x: i32,
    y: i32,
}

#[cfg(target_os = "windows")]
#[link(name = "user32")]
unsafe extern "system" {
    fn GetCursorPos(lp_point: *mut WinPoint) -> i32;
}

impl CommandExt {
    #[cfg(target_os = "windows")]
    fn show_in_explorer(path: &Path) -> std::io::Result<()> {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .map(|_| ())
    }

    #[cfg(not(target_os = "windows"))]
    fn show_in_explorer(_path: &Path) -> std::io::Result<()> {
        Ok(())
    }

    /// Play a video file with the system's default player.
    #[cfg(target_os = "windows")]
    fn open_file(path: &Path) -> std::io::Result<()> {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &path.display().to_string()])
            .spawn()
            .map(|_| ())
    }

    #[cfg(not(target_os = "windows"))]
    fn open_file(_path: &Path) -> std::io::Result<()> {
        Ok(())
    }

    /// Open a folder in Explorer.
    #[cfg(target_os = "windows")]
    fn open_folder(path: &Path) -> std::io::Result<()> {
        std::process::Command::new("explorer")
            .arg(path.as_os_str())
            .spawn()
            .map(|_| ())
    }

    #[cfg(not(target_os = "windows"))]
    fn open_folder(_path: &Path) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, SpreadCtl, add_missing_key_order, card_frame, egui};
    use super::{Language, finalize_overwrite};
    use super::{frame_time_label, selected_trim, timeline_time, trim_time_labels_are_close};
    use std::{fs, time::UNIX_EPOCH};

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let id = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after the epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vc-{tag}-{id}"));
        fs::create_dir_all(&dir).expect("scratch dir should be created");
        dir
    }

    #[test]
    fn overwrite_replaces_source_and_keeps_its_name() {
        let dir = scratch_dir("overwrite-plain");
        let source = dir.join("movie.mp4");
        let encoded = dir.join("compress-movie.mp4");
        fs::write(&source, b"orig").expect("source");
        fs::write(&encoded, b"new").expect("encoded");

        finalize_overwrite(&source, &encoded, false, Language::Ru)
            .expect("the swap should succeed");

        assert_eq!(fs::read(&source).expect("source remains"), b"new");
        assert!(!encoded.exists(), "the prefixed file is consumed");
        fs::remove_dir_all(&dir).expect("scratch dir removed");
    }

    #[test]
    fn overwrite_with_backup_moves_original_aside() {
        let dir = scratch_dir("overwrite-backup");
        let source = dir.join("movie.mp4");
        let encoded = dir.join("compress-movie.mp4");
        fs::write(&source, b"orig").expect("source");
        fs::write(&encoded, b"new").expect("encoded");

        finalize_overwrite(&source, &encoded, true, Language::Ru).expect("the swap should succeed");

        let backup = dir.join("Backup").join("movie.mp4");
        assert_eq!(fs::read(&source).expect("source now compressed"), b"new");
        assert_eq!(
            fs::read(&backup).expect("original saved in Backup"),
            b"orig"
        );
        assert!(!encoded.exists(), "the prefixed file is consumed");
        fs::remove_dir_all(&dir).expect("scratch dir removed");
    }

    #[test]
    fn formats_selected_frame_and_time() {
        assert_eq!(frame_time_label(0.5, 120.0, 30.0), "1800 / 00:01:00");
        assert_eq!(frame_time_label(1.0, 10.0, 25.0), "248 / 00:00:09");
    }

    #[test]
    fn formats_trim_timeline_times() {
        assert_eq!(timeline_time(0.0), "00:00:00");
        assert_eq!(timeline_time(62.6), "00:01:03");
        assert_eq!(timeline_time(3_661.0), "01:01:01");
    }

    #[test]
    fn moves_the_end_time_right_when_trim_labels_would_overlap() {
        assert!(trim_time_labels_are_close(50.0, 149.0));
        assert!(!trim_time_labels_are_close(50.0, 150.0));
    }

    #[test]
    fn trim_uses_the_full_file_duration() {
        assert_eq!(selected_trim(120.0, 0.0, 30.0), Some((0.0, 30.0)));
        assert_eq!(selected_trim(120.0, 20.0, 80.0), Some((20.0, 80.0)));
        assert_eq!(selected_trim(120.0, 0.0, 120.0), None);
    }

    #[test]
    fn new_ffmpeg_keys_are_added_to_an_existing_config() {
        let mut config = Config::default();
        config.key_order.clear();
        assert!(add_missing_key_order(&mut config));
        assert!(
            config
                .key_order
                .iter()
                .any(|key| key == "-svtav1-params tune=0:enable-tf=0")
        );
        assert!(!add_missing_key_order(&mut config));
    }

    // The advanced-tab tile grid feeds each card's measured height back as the next
    // frame's min_height, and `card_frame` feeds a per-card spread (extra inter-field
    // spacing) back so a stretched card spreads its deficit over the gaps instead of
    // parking a dead strip under the last field. Any constant error in that
    // bookkeeping compounds per frame and the blocks grow without bound, so pin the
    // fixed point down in a headless egui pass shaped like draw_advanced. The content
    // mirrors the real cards (labels, ComboBoxes sized to available_width, DragValues,
    // a TextEdit+button row) because card width is content-driven in egui: those are
    // exactly the widgets that made the cards different widths and the column's right
    // edge ragged. The edges the user asked for are asserted on the returned rects:
    // every row pair (Качество/ключи, Видео/Аудио, Куда сохранять/Пресеты) has both
    // top and bottom edges on one horizontal, and every card of a column shares one
    // vertical edge (equal widths at equal column x).
    #[test]
    fn tiled_card_edges_align() {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 3000.0),
            )),
            ..Default::default()
        };
        // 0: «Качество», 1: «Видео», 4: «Куда сохранять» (left);
        // 2: ключи, 3: «Аудио», 5: «Пресеты» (right).
        let column_width = 320.0;
        let mut heights = [0.0f32; 6];
        let mut spreads = [SpreadCtl::default(); 6];
        let mut rects = [egui::Rect::NOTHING; 6];
        // Each row's pair converges to a common height after a frame, and the spread
        // controller settles on the row height in another frame or two — an old bad
        // inner-margin constant grew every frame forever, which is exactly what the
        // per-frame no-growth guard must keep catching.
        for frame in 0..10 {
            let row_top = heights[0].max(heights[2]);
            let row_mid = heights[1].max(heights[3]);
            let row_bot = heights[4].max(heights[5]);
            let mut out = [0.0f32; 6];
            let mut out_rects = [egui::Rect::NOTHING; 6];
            // `selected` doubles as a stress case: a ComboBox button is at least as
            // wide as its natural text, so a long selected label (a real preset name
            // or ffmpeg key) must wrap, not widen the card.
            let combo = |ui: &mut egui::Ui, id: &'static str, selected: &str| {
                egui::ComboBox::from_id_salt(id)
                    .selected_text(selected)
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        ui.label("option");
                    });
            };
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(column_width);
                        out_rects[0] =
                            card_frame(ui, "Quality".into(), row_top, &mut spreads[0], |ui| {
                                ui.label("CRF (меньше — лучше)");
                                combo(ui, "t_container", "MP4");
                                combo(ui, "t_codec", "H.264 / HEVC");
                                ui.add(
                                    egui::DragValue::new(&mut 1.0f32)
                                        .range(0..=200_000)
                                        .suffix(" кбит/с"),
                                );
                                combo(ui, "t_resolution", "3840×2160");
                            });
                        ui.add_space(10.0);
                        out_rects[1] =
                            card_frame(ui, "Video".into(), row_mid, &mut spreads[1], |ui| {
                                ui.label("Интервал ключевых кадров");
                                combo(ui, "t_fps", "Как в источнике");
                                combo(ui, "t_gop", "2 секунды");
                            });
                        ui.add_space(10.0);
                        out_rects[4] = card_frame(
                            ui,
                            "Where to save".into(),
                            row_bot,
                            &mut spreads[4],
                            |ui| {
                                ui.label("Папка сохранения (если пусто — в ту же папку)");
                                // Mirror of the real row: measured button, field fills.
                                let browse = "Обзор…".to_owned();
                                let galley = ui.painter().layout_no_wrap(
                                    browse.clone(),
                                    egui::TextStyle::Button.resolve(ui.style()),
                                    egui::Color32::PLACEHOLDER,
                                );
                                let reserve = galley.size().x
                                    + 2.0 * ui.spacing().button_padding.x
                                    + ui.spacing().item_spacing.x;
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut String::new())
                                            .desired_width(ui.available_width() - reserve),
                                    );
                                    ui.add(egui::Button::new(browse));
                                });
                            },
                        );
                    });
                    ui.add_space(12.0);
                    ui.vertical(|ui| {
                        ui.set_width(column_width);
                        out_rects[2] =
                            card_frame(ui, "Keys".into(), row_top, &mut spreads[2], |ui| {
                                // Mirror of the real card: 14 two-row checkbox rows
                                // (key, then a long small description capped at two
                                // rows) — long descriptions must ellipsize, not
                                // widen the card.
                                for n in 0..14 {
                                    let mut job = egui::text::LayoutJob::default();
                                    job.append(
                                        "-vf hqdn3d=1.5:1.5:6:6",
                                        0.0,
                                        egui::TextFormat::simple(
                                            egui::FontId::proportional(13.5),
                                            egui::Color32::WHITE,
                                        ),
                                    );
                                    let small = egui::FontId::proportional(11.0);
                                    job.append(
                                        "\n",
                                        0.0,
                                        egui::TextFormat::simple(
                                            small.clone(),
                                            egui::Color32::GRAY,
                                        ),
                                    );
                                    job.append(
                                        &format!("очень длинное описание ключа {n} "),
                                        0.0,
                                        egui::TextFormat::simple(small, egui::Color32::GRAY),
                                    );
                                    job.wrap.max_rows = 2;
                                    ui.checkbox(&mut false, job);
                                }
                                ui.label(egui::RichText::new("-sn    -vf hqdn3d").small());
                            });
                        ui.add_space(10.0);
                        out_rects[3] =
                            card_frame(ui, "Audio".into(), row_mid, &mut spreads[3], |ui| {
                                combo(ui, "t_audio_codec", "AAC");
                                ui.checkbox(&mut true, "Многодорожечное аудио");
                                combo(ui, "t_loudnorm", "Нет");
                            });
                        ui.add_space(10.0);
                        out_rects[5] =
                            card_frame(ui, "Presets".into(), row_bot, &mut spreads[5], |ui| {
                                combo(
                                    ui,
                                    "t_preset",
                                    "Очень длинное имя пользовательского пресета",
                                );
                                ui.horizontal_wrapped(|ui| {
                                    let _ = ui.button("+");
                                    let _ = ui.button("Сохранить");
                                    let _ = ui.button("Переименовать");
                                    let _ = ui.button("Удалить");
                                });
                            });
                    });
                });
            });
            output.textures_delta.clear();
            let previous = heights;
            for (slot, rect) in out.iter_mut().zip(out_rects) {
                *slot = rect.height();
            }
            // Steady state must be frozen, not merely bounded: with identical
            // input every repaint has to return bit-identical rects, otherwise a
            // repaint with no user input moves pixels — the jitter the cards used
            // to show (text crawling a couple of px, combos seeming to pulse).
            if frame >= 4 {
                for index in 0..6 {
                    assert!(
                        (rects[index].min - out_rects[index].min).length() < 0.01
                            && (rects[index].max - out_rects[index].max).length() < 0.01,
                        "card {index} moves between repaints: {:?} -> {:?}",
                        rects[index],
                        out_rects[index],
                    );
                }
            }
            heights = out;
            rects = out_rects;
            // No card grows past its settled row height — the spread controller may
            // move height INSIDE a card (bigger gaps, shorter trailing pad) but the
            // rect itself must sit on the row height once the pair converged.
            if frame >= 3 {
                for index in 0..6 {
                    assert!(
                        heights[index] <= previous[index] + 0.5,
                        "card {index} height grows: {} -> {}",
                        previous[index],
                        heights[index]
                    );
                }
            }
        }
        // Every row pair: top edges level AND bottom edges level.
        for (left, right) in [(0, 2), (1, 3), (4, 5)] {
            assert!(
                (rects[left].min.y - rects[right].min.y).abs() < 1.0,
                "row ({left},{right}) tops not level: {} vs {}",
                rects[left].min.y,
                rects[right].min.y
            );
            assert!(
                (rects[left].max.y - rects[right].max.y).abs() < 1.0,
                "row ({left},{right}) bottoms not level: {} vs {}",
                rects[left].max.y,
                rects[right].max.y
            );
        }
        // Every card is exactly the column wide — both columns, so the cards of each
        // column sit on one vertical line at both edges.
        for (index, rect) in rects.iter().enumerate() {
            assert!(
                (rect.width() - column_width).abs() < 1.0,
                "card {index} width {} != column {column_width}",
                rect.width()
            );
        }
        for group in [&[0usize, 1, 4][..], &[2, 3, 5][..]] {
            let anchor = rects[group[0]].max.x;
            for &index in group {
                assert!(
                    (rects[index].max.x - anchor).abs() < 1.0,
                    "card {index} right edge {} off the column line {anchor}",
                    rects[index].max.x
                );
            }
        }
        // A stretched card tops out around its natural partner: the 14-row key list
        // reaches ~530px, so this only fires on true runaway growth — which the
        // per-frame guard above catches anyway.
        assert!(heights[0] < 600.0, "runaway card height: {}", heights[0]);
    }

    #[test]
    fn presets_sort_by_name_case_insensitively() {
        use super::{EncodeSettings, UserPreset, sort_presets};
        let mut config = Config::default();
        for name in [
            "SVT-AV1 · Normal",
            "аудио",
            "H.264 · Normal",
            "svt-av1 · low",
        ] {
            config.presets.push(UserPreset {
                name: name.to_owned(),
                settings: EncodeSettings::default(),
            });
        }
        sort_presets(&mut config);
        let names: Vec<&str> = config.presets.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "H.264 · Normal",
                "svt-av1 · low",
                "SVT-AV1 · Normal",
                "аудио"
            ]
        );
    }
}
