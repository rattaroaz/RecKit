//! Settings persistence for RecKit.
//!
//! Stored as a simple `key=value` text file in
//! `%APPDATA%\RecKit\settings.txt` (std only, no serde).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Container formats offered in the Video tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Mp4,
    Mkv,
    Webm,
    Mov,
    Avi,
    Gif,
}

impl Container {
    pub fn as_str(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Mkv => "mkv",
            Container::Webm => "webm",
            Container::Mov => "mov",
            Container::Avi => "avi",
            Container::Gif => "gif",
        }
    }

    pub fn from_str(s: &str) -> Container {
        match s.to_ascii_lowercase().as_str() {
            "mkv" => Container::Mkv,
            "webm" => Container::Webm,
            "mov" => Container::Mov,
            "avi" => Container::Avi,
            "gif" => Container::Gif,
            _ => Container::Mp4,
        }
    }

    pub fn all() -> [Container; 6] {
        [
            Container::Mp4,
            Container::Mkv,
            Container::Webm,
            Container::Mov,
            Container::Avi,
            Container::Gif,
        ]
    }
}

/// Video codecs verified to work with Primo's ffmpeg build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    X264,
    Hevc,
    Vp8,
    Mpeg4,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::X264 => "x264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Vp8 => "vp8",
            VideoCodec::Mpeg4 => "mpeg4",
        }
    }

    pub fn from_str(s: &str) -> VideoCodec {
        match s.to_ascii_lowercase().as_str() {
            "hevc" | "h265" | "libx265" | "hevc_nvenc" => VideoCodec::Hevc,
            "vp8" | "libvpx" => VideoCodec::Vp8,
            "mpeg4" => VideoCodec::Mpeg4,
            _ => VideoCodec::X264,
        }
    }

    pub fn all() -> [VideoCodec; 4] {
        [VideoCodec::X264, VideoCodec::Hevc, VideoCodec::Vp8, VideoCodec::Mpeg4]
    }
}

/// Audio codecs verified to work with Primo's ffmpeg build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    Mp3,
    Opus,
}

impl AudioCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioCodec::Aac => "aac",
            AudioCodec::Mp3 => "mp3",
            AudioCodec::Opus => "opus",
        }
    }

    pub fn from_str(s: &str) -> AudioCodec {
        match s.to_ascii_lowercase().as_str() {
            "mp3" => AudioCodec::Mp3,
            "opus" => AudioCodec::Opus,
            _ => AudioCodec::Aac,
        }
    }

    pub fn all() -> [AudioCodec; 3] {
        [AudioCodec::Aac, AudioCodec::Mp3, AudioCodec::Opus]
    }
}

/// Capture mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    Fullscreen,
    Window,
    Area,
}

impl CaptureMode {
    pub fn as_str(self) -> &'static str {
        match self {
            CaptureMode::Fullscreen => "Fullscreen",
            CaptureMode::Window => "Window",
            CaptureMode::Area => "Area",
        }
    }

    pub fn from_str(s: &str) -> CaptureMode {
        match s.to_ascii_lowercase().as_str() {
            "window" => CaptureMode::Window,
            "area" => CaptureMode::Area,
            _ => CaptureMode::Fullscreen,
        }
    }
}

/// Snapshot file format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotFormat {
    Png,
    Jpg,
    Bmp,
}

impl SnapshotFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            SnapshotFormat::Png => "png",
            SnapshotFormat::Jpg => "jpg",
            SnapshotFormat::Bmp => "bmp",
        }
    }

    pub fn from_str(s: &str) -> SnapshotFormat {
        match s.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => SnapshotFormat::Jpg,
            "bmp" => SnapshotFormat::Bmp,
            _ => SnapshotFormat::Png,
        }
    }

    pub fn all() -> [SnapshotFormat; 3] {
        [SnapshotFormat::Png, SnapshotFormat::Jpg, SnapshotFormat::Bmp]
    }
}

pub const CAMERA_VIEW_MIN: u32 = 64;
pub const CAMERA_VIEW_MAX: u32 = 1600;

/// Camera PiP shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewShape {
    Rectangle,
    Ellipse,
    Circle,
}

impl ViewShape {
    pub fn as_str(self) -> &'static str {
        match self {
            ViewShape::Rectangle => "Rectangle",
            ViewShape::Ellipse => "Oval",
            ViewShape::Circle => "Circle",
        }
    }

    pub fn from_str(s: &str) -> ViewShape {
        match s.to_ascii_lowercase().as_str() {
            "ellipse" | "oval" => ViewShape::Ellipse,
            "circle" => ViewShape::Circle,
            _ => ViewShape::Rectangle,
        }
    }
}

/// Camera PiP corner placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl CameraCorner {
    pub fn as_str(self) -> &'static str {
        match self {
            CameraCorner::TopLeft => "Top-Left",
            CameraCorner::TopRight => "Top-Right",
            CameraCorner::BottomLeft => "Bottom-Left",
            CameraCorner::BottomRight => "Bottom-Right",
        }
    }

    pub fn from_str(s: &str) -> CameraCorner {
        match s.to_ascii_lowercase().as_str() {
            "top-left" | "topleft" => CameraCorner::TopLeft,
            "top-right" | "topright" => CameraCorner::TopRight,
            "bottom-left" | "bottomleft" => CameraCorner::BottomLeft,
            _ => CameraCorner::BottomRight,
        }
    }

    pub fn all() -> [CameraCorner; 4] {
        [
            CameraCorner::TopLeft,
            CameraCorner::TopRight,
            CameraCorner::BottomLeft,
            CameraCorner::BottomRight,
        ]
    }
}

/// Magnifier lens shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MagnifierShape {
    Circle,
    Ellipse,
    Rectangle,
}

impl MagnifierShape {
    pub fn as_str(self) -> &'static str {
        match self {
            MagnifierShape::Circle => "Circle",
            MagnifierShape::Ellipse => "Ellipse",
            MagnifierShape::Rectangle => "Rectangle",
        }
    }

    pub fn from_str(s: &str) -> MagnifierShape {
        match s.to_ascii_lowercase().as_str() {
            "ellipse" => MagnifierShape::Ellipse,
            "rectangle" => MagnifierShape::Rectangle,
            _ => MagnifierShape::Circle,
        }
    }
}

pub const X264_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
];

/// Clamp an area rectangle to sensible bounds (>= 32x32, even dimensions).
pub fn clamp_area_rect(x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
    let cw = (w.clamp(32, 7680) / 2) * 2;
    let ch = (h.clamp(32, 4320) / 2) * 2;
    (x.clamp(-16384, 16384), y.clamp(-16384, 16384), cw.max(32), ch.max(32))
}

/// Compute seconds from `now` until `target_hour:target_minute` (wraps to next day if passed).
pub fn seconds_until_scheduled_start(
    now_hour: u32,
    now_minute: u32,
    now_second: u32,
    target_hour: u32,
    target_minute: u32,
) -> u64 {
    let now_secs = (now_hour.min(23) as u64) * 3600
        + (now_minute.min(59) as u64) * 60
        + (now_second.min(59) as u64);
    let target_secs = (target_hour.min(23) as u64) * 3600 + (target_minute.min(59) as u64) * 60;
    if target_secs >= now_secs {
        target_secs - now_secs
    } else {
        86400 - now_secs + target_secs
    }
}

/// All persisted user settings.
#[derive(Clone, Debug)]
pub struct Settings {
    // --- Screencast ---
    pub capture_mode: CaptureMode,
    pub monitor_index: usize,
    pub area_x: i32,
    pub area_y: i32,
    pub area_w: i32,
    pub area_h: i32,
    pub record_mouse_cursor: bool,
    pub countdown_seconds: u32,
    pub fps: u32,
    pub video_folder: PathBuf,

    // --- Video / Format ---
    pub container: Container,
    pub video_codec: VideoCodec,
    pub x264_preset: String,
    pub x264_crf: u32,
    pub audio_codec: AudioCodec,

    // --- Audio ---
    pub microphone: bool,
    pub system_sound: bool,
    pub mute: bool,
    pub audio_device: String,

    // --- Camera ---
    pub camera_on: bool,
    pub camera_device: String,
    pub camera_resolution: String,
    pub camera_view_shape: ViewShape,
    pub camera_corner: CameraCorner,
    pub camera_mirror_horizontal: bool,
    pub camera_mirror_vertical: bool,
    pub camera_window_size: u32,
    /// Floating viewer width/height in px (circle keeps them equal).
    pub camera_width: u32,
    pub camera_height: u32,
    /// Camera zoom in percent of raw camera pixels (15..=250, default 60).
    pub camera_zoom: u32,
    pub camera_remove_background: bool,
    pub camera_bg_tolerance: u32,
    pub camera_bg_edge_smoothing: u32,
    pub camera_bg_capture_delay_secs: u32,
    pub camera_bg_show_border_when_keyed: bool,

    // --- Showclick & Halo ---
    pub showclick_on: bool,
    pub showclick_halo: bool,
    pub halo_diameter: u32,
    pub halo_opacity: u32,
    pub showclick_circle_size: u32,
    pub showclick_circle_opacity: u32,
    pub showclick_circle_showtime: u32,

    // --- Magnifier ---
    pub magnifier_on: bool,
    pub magnifier_shape: MagnifierShape,
    pub magnifier_size: u32,
    pub magnifier_zoom: u32,

    // --- Snapshot ---
    pub snapshot_capture_mode: CaptureMode,
    pub snapshot_format: SnapshotFormat,
    pub snapshot_folder: PathBuf,
    pub snapshot_wait_seconds: u32,
    pub snapshot_copy_clipboard: bool,

    // --- Timers & Misc ---
    pub stop_recording_after: bool,
    pub stop_after_hours: u32,
    pub stop_after_minutes: u32,
    pub stop_after_seconds: u32,
    pub start_at_enabled: bool,
    pub start_at_hour: u32,
    pub start_at_minute: u32,
    pub minimized_when_recording_starts: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            capture_mode: CaptureMode::Fullscreen,
            monitor_index: 0,
            area_x: 320,
            area_y: 180,
            area_w: 1280,
            area_h: 720,
            record_mouse_cursor: true,
            countdown_seconds: 0,
            fps: 25,
            video_folder: default_video_folder(),

            container: Container::Mp4,
            video_codec: VideoCodec::X264,
            x264_preset: "veryfast".to_string(),
            x264_crf: 23,
            audio_codec: AudioCodec::Aac,

            microphone: false,
            system_sound: false,
            mute: false,
            audio_device: String::new(),

            camera_on: false,
            camera_device: String::new(),
            camera_resolution: "320x240".to_string(),
            camera_view_shape: ViewShape::Rectangle,
            camera_corner: CameraCorner::BottomRight,
            camera_mirror_horizontal: false,
            camera_mirror_vertical: false,
            camera_window_size: 280,
            camera_width: 280,
            camera_height: 210,
            camera_zoom: 60,
            camera_remove_background: false,
            camera_bg_tolerance: 30,
            camera_bg_edge_smoothing: 50,
            camera_bg_capture_delay_secs: 5,
            camera_bg_show_border_when_keyed: false,

            showclick_on: false,
            showclick_halo: false,
            halo_diameter: 48,
            halo_opacity: 45,
            showclick_circle_size: 44,
            showclick_circle_opacity: 80,
            showclick_circle_showtime: 1,

            magnifier_on: false,
            magnifier_shape: MagnifierShape::Circle,
            magnifier_size: 220,
            magnifier_zoom: 2,

            snapshot_capture_mode: CaptureMode::Fullscreen,
            snapshot_format: SnapshotFormat::Png,
            snapshot_folder: default_snapshot_folder(),
            snapshot_wait_seconds: 0,
            snapshot_copy_clipboard: true,

            stop_recording_after: false,
            stop_after_hours: 0,
            stop_after_minutes: 0,
            stop_after_seconds: 30,
            start_at_enabled: false,
            start_at_hour: 12,
            start_at_minute: 0,
            minimized_when_recording_starts: false,
        }
    }
}

pub fn default_video_folder() -> PathBuf {
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join("Videos")
}

pub fn default_snapshot_folder() -> PathBuf {
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join("Pictures").join("RecKit")
}

pub fn settings_dir() -> PathBuf {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(appdata).join("RecKit")
}

pub const LEGACY_SETTINGS_DIR_NAME: &str = "vokoscreenng-rust";

/// Copy settings and the saved camera background from the old vokoscreenng-rust
/// folder into the RecKit folder the first time RecKit starts.
pub fn migrate_legacy_settings_dir() -> bool {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    migrate_settings_dir_from(&PathBuf::from(&appdata).join(LEGACY_SETTINGS_DIR_NAME), &settings_dir())
}

pub fn migrate_settings_dir_from(legacy: &Path, new_dir: &Path) -> bool {
    if new_dir.join("settings.txt").exists() || !legacy.is_dir() {
        return false;
    }
    if fs::create_dir_all(new_dir).is_err() {
        return false;
    }
    let mut copied = false;
    for name in ["settings.txt", "camera_background.ref"] {
        let src = legacy.join(name);
        if src.is_file() && fs::copy(&src, new_dir.join(name)).is_ok() {
            copied = true;
        }
    }
    copied
}

pub fn settings_path() -> PathBuf {
    settings_dir().join("settings.txt")
}

fn bool_str(b: bool) -> String {
    if b { "true".into() } else { "false".into() }
}

fn parse_bool(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

impl Settings {
    /// Clamp viewer size and keep a circle square.
    pub fn normalize_camera_view(&mut self) {
        self.camera_width = self.camera_width.clamp(CAMERA_VIEW_MIN, CAMERA_VIEW_MAX);
        self.camera_height = self.camera_height.clamp(CAMERA_VIEW_MIN, CAMERA_VIEW_MAX);
        if self.camera_view_shape == ViewShape::Circle {
            self.camera_height = self.camera_width;
        }
        self.camera_window_size = self.camera_width;
    }


    pub fn load() -> Settings {
        Settings::load_from(&settings_path()).unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> io::Result<Settings> {
        let text = fs::read_to_string(path)?;
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        Ok(Settings::from_map(&map))
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&settings_path())
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = String::from("# RecKit settings\n");
        for (k, v) in self.to_map() {
            out.push_str(&format!("{}={}\n", k, v));
        }
        fs::write(path, out)
    }

    fn to_map(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("capture_mode".into(), self.capture_mode.as_str().into());
        m.insert("monitor_index".into(), self.monitor_index.to_string());
        m.insert("area_x".into(), self.area_x.to_string());
        m.insert("area_y".into(), self.area_y.to_string());
        m.insert("area_w".into(), self.area_w.to_string());
        m.insert("area_h".into(), self.area_h.to_string());
        m.insert("record_mouse_cursor".into(), bool_str(self.record_mouse_cursor));
        m.insert("countdown_seconds".into(), self.countdown_seconds.to_string());
        m.insert("fps".into(), self.fps.to_string());
        m.insert("video_folder".into(), self.video_folder.display().to_string());

        m.insert("container".into(), self.container.as_str().into());
        m.insert("video_codec".into(), self.video_codec.as_str().into());
        m.insert("x264_preset".into(), self.x264_preset.clone());
        m.insert("x264_crf".into(), self.x264_crf.to_string());
        m.insert("audio_codec".into(), self.audio_codec.as_str().into());

        m.insert("microphone".into(), bool_str(self.microphone));
        m.insert("system_sound".into(), bool_str(self.system_sound));
        m.insert("mute".into(), bool_str(self.mute));
        m.insert("audio_device".into(), self.audio_device.clone());

        m.insert("camera_on".into(), bool_str(self.camera_on));
        m.insert("camera_device".into(), self.camera_device.clone());
        m.insert("camera_resolution".into(), self.camera_resolution.clone());
        m.insert("camera_view_shape".into(), self.camera_view_shape.as_str().into());
        m.insert("camera_corner".into(), self.camera_corner.as_str().into());
        m.insert("camera_mirror_horizontal".into(), bool_str(self.camera_mirror_horizontal));
        m.insert("camera_mirror_vertical".into(), bool_str(self.camera_mirror_vertical));
        m.insert("camera_window_size".into(), self.camera_window_size.to_string());
        m.insert("camera_shape".into(), self.camera_view_shape.as_str().to_ascii_lowercase());
        m.insert("camera_width".into(), self.camera_width.to_string());
        m.insert("camera_height".into(), self.camera_height.to_string());
        m.insert("camera_zoom".into(), self.camera_zoom.to_string());
        m.insert("camera_remove_background".into(), bool_str(self.camera_remove_background));
        m.insert("camera_bg_tolerance".into(), self.camera_bg_tolerance.to_string());
        m.insert("camera_bg_edge_smoothing".into(), self.camera_bg_edge_smoothing.to_string());
        m.insert("camera_bg_capture_delay_secs".into(), self.camera_bg_capture_delay_secs.to_string());
        m.insert("camera_bg_show_border_when_keyed".into(), bool_str(self.camera_bg_show_border_when_keyed));

        m.insert("showclick_on".into(), bool_str(self.showclick_on));
        m.insert("showclick_halo".into(), bool_str(self.showclick_halo));
        m.insert("halo_diameter".into(), self.halo_diameter.to_string());
        m.insert("halo_opacity".into(), self.halo_opacity.to_string());
        m.insert("showclick_circle_size".into(), self.showclick_circle_size.to_string());
        m.insert("showclick_circle_opacity".into(), self.showclick_circle_opacity.to_string());
        m.insert("showclick_circle_showtime".into(), self.showclick_circle_showtime.to_string());

        m.insert("magnifier_on".into(), bool_str(self.magnifier_on));
        m.insert("magnifier_shape".into(), self.magnifier_shape.as_str().into());
        m.insert("magnifier_size".into(), self.magnifier_size.to_string());
        m.insert("magnifier_zoom".into(), self.magnifier_zoom.to_string());

        m.insert("snapshot_capture_mode".into(), self.snapshot_capture_mode.as_str().into());
        m.insert("snapshot_format".into(), self.snapshot_format.as_str().into());
        m.insert("snapshot_folder".into(), self.snapshot_folder.display().to_string());
        m.insert("snapshot_wait_seconds".into(), self.snapshot_wait_seconds.to_string());
        m.insert("snapshot_copy_clipboard".into(), bool_str(self.snapshot_copy_clipboard));

        m.insert("stop_recording_after".into(), bool_str(self.stop_recording_after));
        m.insert("stop_after_hours".into(), self.stop_after_hours.to_string());
        m.insert("stop_after_minutes".into(), self.stop_after_minutes.to_string());
        m.insert("stop_after_seconds".into(), self.stop_after_seconds.to_string());
        m.insert("start_at_enabled".into(), bool_str(self.start_at_enabled));
        m.insert("start_at_hour".into(), self.start_at_hour.to_string());
        m.insert("start_at_minute".into(), self.start_at_minute.to_string());
        m.insert("minimized_when_recording_starts".into(), bool_str(self.minimized_when_recording_starts));
        m
    }

    fn from_map(m: &BTreeMap<String, String>) -> Settings {
        let mut s = Settings::default();
        let get = |k: &str| m.get(k).map(|v| v.as_str());

        if let Some(v) = get("capture_mode") { s.capture_mode = CaptureMode::from_str(v); }
        if let Some(v) = get("monitor_index").and_then(|v| v.parse().ok()) { s.monitor_index = v; }
        if let Some(v) = get("area_x").and_then(|v| v.parse().ok()) { s.area_x = v; }
        if let Some(v) = get("area_y").and_then(|v| v.parse().ok()) { s.area_y = v; }
        if let Some(v) = get("area_w").and_then(|v| v.parse().ok()) { s.area_w = v; }
        if let Some(v) = get("area_h").and_then(|v| v.parse().ok()) { s.area_h = v; }
        let (cx, cy, cw, ch) = clamp_area_rect(s.area_x, s.area_y, s.area_w, s.area_h);
        s.area_x = cx; s.area_y = cy; s.area_w = cw; s.area_h = ch;

        if let Some(v) = get("record_mouse_cursor") { s.record_mouse_cursor = parse_bool(v); }
        if let Some(v) = get("countdown_seconds").and_then(|v| v.parse::<u32>().ok()) { s.countdown_seconds = v.min(10); }
        if let Some(v) = get("fps").and_then(|v| v.parse::<u32>().ok()) { s.fps = v.clamp(5, 60); }
        if let Some(v) = get("video_folder") { if !v.is_empty() { s.video_folder = PathBuf::from(v); } }

        if let Some(v) = get("container") { s.container = Container::from_str(v); }
        if let Some(v) = get("video_codec") { s.video_codec = VideoCodec::from_str(v); }
        if let Some(v) = get("x264_preset") { if X264_PRESETS.contains(&v) { s.x264_preset = v.to_string(); } }
        if let Some(v) = get("x264_crf").and_then(|v| v.parse::<u32>().ok()) { s.x264_crf = v.min(51); }
        if let Some(v) = get("audio_codec") { s.audio_codec = AudioCodec::from_str(v); }

        if let Some(v) = get("microphone") { s.microphone = parse_bool(v); }
        if let Some(v) = get("system_sound") { s.system_sound = parse_bool(v); }
        if let Some(v) = get("mute") { s.mute = parse_bool(v); }
        if let Some(v) = get("audio_device") { s.audio_device = v.to_string(); }

        if let Some(v) = get("camera_on") { s.camera_on = parse_bool(v); }
        if let Some(v) = get("camera_device") { s.camera_device = v.to_string(); }
        if let Some(v) = get("camera_resolution") { s.camera_resolution = v.to_string(); }
        if let Some(v) = get("camera_view_shape") { s.camera_view_shape = ViewShape::from_str(v); }
        if let Some(v) = get("camera_shape") { s.camera_view_shape = ViewShape::from_str(v); }
        if let Some(v) = get("camera_corner") { s.camera_corner = CameraCorner::from_str(v); }
        if let Some(v) = get("camera_mirror_horizontal") { s.camera_mirror_horizontal = parse_bool(v); }
        if let Some(v) = get("camera_mirror_vertical") { s.camera_mirror_vertical = parse_bool(v); }
        if let Some(v) = get("camera_window_size").and_then(|v| v.parse::<u32>().ok()) { s.camera_window_size = v.clamp(120, 640); }
        let legacy_w = s.camera_window_size.clamp(CAMERA_VIEW_MIN, CAMERA_VIEW_MAX);
        s.camera_width = legacy_w;
        s.camera_height = (legacy_w * 3 / 4).max(CAMERA_VIEW_MIN);
        if let Some(v) = get("camera_width").and_then(|v| v.parse::<u32>().ok()) { s.camera_width = v; }
        if let Some(v) = get("camera_height").and_then(|v| v.parse::<u32>().ok()) { s.camera_height = v; }
        s.normalize_camera_view();
        if let Some(v) = get("camera_zoom").and_then(|v| v.parse::<u32>().ok()) { s.camera_zoom = v; }
        s.camera_zoom = s.camera_zoom.clamp(15, 250);
        if let Some(v) = get("camera_remove_background") { s.camera_remove_background = parse_bool(v); }
        if let Some(v) = get("camera_bg_tolerance").and_then(|v| v.parse::<u32>().ok()) { s.camera_bg_tolerance = v.clamp(5, 100); }
        if let Some(v) = get("camera_bg_edge_smoothing").and_then(|v| v.parse::<u32>().ok()) { s.camera_bg_edge_smoothing = v.clamp(0, 100); }
        if let Some(v) = get("camera_bg_capture_delay_secs").and_then(|v| v.parse::<u32>().ok()) { s.camera_bg_capture_delay_secs = v.min(15); }
        if let Some(v) = get("camera_bg_show_border_when_keyed") { s.camera_bg_show_border_when_keyed = parse_bool(v); }

        if let Some(v) = get("showclick_on") { s.showclick_on = parse_bool(v); }
        if let Some(v) = get("showclick_halo") { s.showclick_halo = parse_bool(v); }
        if let Some(v) = get("halo_diameter").and_then(|v| v.parse::<u32>().ok()) { s.halo_diameter = v.clamp(16, 160); }
        if let Some(v) = get("halo_opacity").and_then(|v| v.parse::<u32>().ok()) { s.halo_opacity = v.clamp(10, 100); }
        if let Some(v) = get("showclick_circle_size").and_then(|v| v.parse::<u32>().ok()) { s.showclick_circle_size = v.clamp(16, 160); }
        if let Some(v) = get("showclick_circle_opacity").and_then(|v| v.parse::<u32>().ok()) { s.showclick_circle_opacity = v.clamp(10, 100); }
        if let Some(v) = get("showclick_circle_showtime").and_then(|v| v.parse::<u32>().ok()) { s.showclick_circle_showtime = v.clamp(1, 5); }

        if let Some(v) = get("magnifier_on") { s.magnifier_on = parse_bool(v); }
        if let Some(v) = get("magnifier_shape") { s.magnifier_shape = MagnifierShape::from_str(v); }
        if let Some(v) = get("magnifier_size").and_then(|v| v.parse::<u32>().ok()) { s.magnifier_size = v.clamp(120, 420); }
        if let Some(v) = get("magnifier_zoom").and_then(|v| v.parse::<u32>().ok()) { s.magnifier_zoom = v.clamp(2, 4); }

        if let Some(v) = get("snapshot_capture_mode") { s.snapshot_capture_mode = CaptureMode::from_str(v); }
        if let Some(v) = get("snapshot_format") { s.snapshot_format = SnapshotFormat::from_str(v); }
        if let Some(v) = get("snapshot_folder") { if !v.is_empty() { s.snapshot_folder = PathBuf::from(v); } }
        if let Some(v) = get("snapshot_wait_seconds").and_then(|v| v.parse::<u32>().ok()) { s.snapshot_wait_seconds = v.min(10); }
        if let Some(v) = get("snapshot_copy_clipboard") { s.snapshot_copy_clipboard = parse_bool(v); }

        if let Some(v) = get("stop_recording_after") { s.stop_recording_after = parse_bool(v); }
        if let Some(v) = get("stop_after_hours").and_then(|v| v.parse::<u32>().ok()) { s.stop_after_hours = v.min(24); }
        if let Some(v) = get("stop_after_minutes").and_then(|v| v.parse::<u32>().ok()) { s.stop_after_minutes = v.min(59); }
        if let Some(v) = get("stop_after_seconds").and_then(|v| v.parse::<u32>().ok()) { s.stop_after_seconds = v.min(59); }
        if let Some(v) = get("start_at_enabled") { s.start_at_enabled = parse_bool(v); }
        if let Some(v) = get("start_at_hour").and_then(|v| v.parse::<u32>().ok()) { s.start_at_hour = v.min(23); }
        if let Some(v) = get("start_at_minute").and_then(|v| v.parse::<u32>().ok()) { s.start_at_minute = v.min(59); }
        if let Some(v) = get("minimized_when_recording_starts") { s.minimized_when_recording_starts = parse_bool(v); }
        s
    }
}

/// Local calendar date/time parts for timestamped filenames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTimeParts {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl DateTimeParts {
    pub fn now_local() -> DateTimeParts {
        #[cfg(windows)]
        {
            use windows::Win32::System::SystemInformation::GetLocalTime;
            let st = unsafe { GetLocalTime() };
            DateTimeParts {
                year: st.wYear as u32,
                month: st.wMonth as u32,
                day: st.wDay as u32,
                hour: st.wHour as u32,
                minute: st.wMinute as u32,
                second: st.wSecond as u32,
            }
        }
        #[cfg(not(windows))]
        {
            DateTimeParts { year: 2026, month: 1, day: 1, hour: 0, minute: 0, second: 0 }
        }
    }
}

pub fn output_filename(dt: &DateTimeParts, ext: &str) -> String {
    format!(
        "RecKit-{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.{}",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, ext
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let tmp = std::env::temp_dir().join(format!(
            "reckit-settings-v2-{}.txt",
            std::process::id()
        ));
        let mut s = Settings::default();
        s.capture_mode = CaptureMode::Area;
        s.area_x = -1900;
        s.area_y = 50;
        s.area_w = 800;
        s.area_h = 600;
        s.container = Container::Mkv;
        s.video_codec = VideoCodec::Vp8;
        s.audio_codec = AudioCodec::Opus;
        s.microphone = true;
        s.system_sound = true;
        s.audio_device = "Yeti".to_string();
        s.camera_on = true;
        s.camera_corner = CameraCorner::TopLeft;
        s.camera_remove_background = true;
        s.camera_bg_tolerance = 42;
        s.camera_bg_edge_smoothing = 65;
        s.camera_bg_capture_delay_secs = 8;
        s.camera_bg_show_border_when_keyed = true;
        s.showclick_on = true;
        s.showclick_halo = true;
        s.magnifier_on = true;
        s.magnifier_zoom = 3;
        s.snapshot_format = SnapshotFormat::Bmp;
        s.snapshot_copy_clipboard = false;
        s.start_at_enabled = true;
        s.start_at_hour = 14;
        s.start_at_minute = 30;

        s.save_to(&tmp).expect("save");
        let loaded = Settings::load_from(&tmp).expect("load");
        assert_eq!(loaded.capture_mode, CaptureMode::Area);
        assert_eq!(loaded.area_x, -1900);
        assert_eq!(loaded.area_w, 800);
        assert_eq!(loaded.container, Container::Mkv);
        assert_eq!(loaded.video_codec, VideoCodec::Vp8);
        assert_eq!(loaded.audio_codec, AudioCodec::Opus);
        assert!(loaded.microphone);
        assert!(loaded.system_sound);
        assert_eq!(loaded.audio_device, "Yeti");
        assert!(loaded.camera_on);
        assert_eq!(loaded.camera_corner, CameraCorner::TopLeft);
        assert!(loaded.camera_remove_background);
        assert_eq!(loaded.camera_bg_tolerance, 42);
        assert_eq!(loaded.camera_bg_edge_smoothing, 65);
        assert_eq!(loaded.camera_bg_capture_delay_secs, 8);
        assert!(loaded.camera_bg_show_border_when_keyed);
        assert!(loaded.showclick_on);
        assert!(loaded.showclick_halo);
        assert!(loaded.magnifier_on);
        assert_eq!(loaded.magnifier_zoom, 3);
        assert_eq!(loaded.snapshot_format, SnapshotFormat::Bmp);
        assert!(!loaded.snapshot_copy_clipboard);
        assert!(loaded.start_at_enabled);
        assert_eq!(loaded.start_at_hour, 14);
        assert_eq!(loaded.start_at_minute, 30);
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn camera_background_defaults_and_legacy_file() {
        let d = Settings::default();
        assert!(!d.camera_remove_background);
        assert_eq!(d.camera_bg_tolerance, 30);
        assert_eq!(d.camera_bg_edge_smoothing, 50);
        assert_eq!(d.camera_bg_capture_delay_secs, 5);
        assert!(!d.camera_bg_show_border_when_keyed);
        let tmp = std::env::temp_dir().join(format!(
            "reckit-settings-legacy-{}.txt",
            std::process::id()
        ));
        fs::write(&tmp, "camera_on=true\ncamera_bg_tolerance=500\ncamera_bg_edge_smoothing=77\n").unwrap();
        let loaded = Settings::load_from(&tmp).expect("load");
        assert!(!loaded.camera_remove_background);
        assert_eq!(loaded.camera_bg_tolerance, 100);
        assert_eq!(loaded.camera_bg_edge_smoothing, 77);
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn clamp_area_enforces_minimum_and_even() {
        assert_eq!(clamp_area_rect(-1920, 0, 10, 15), (-1920, 0, 32, 32));
        assert_eq!(clamp_area_rect(100, 200, 801, 603), (100, 200, 800, 602));
    }

    #[test]
    fn scheduled_start_delay_calculation() {
        assert_eq!(seconds_until_scheduled_start(10, 0, 0, 10, 5), 300);
        assert_eq!(seconds_until_scheduled_start(23, 59, 0, 0, 1), 120);
        assert_eq!(seconds_until_scheduled_start(12, 0, 0, 12, 0), 0);
    }

    #[test]
    fn output_filename_format() {
        let dt = DateTimeParts { year: 2026, month: 12, day: 20, hour: 11, minute: 5, second: 9 };
        assert_eq!(output_filename(&dt, "mp4"), "RecKit-2026-12-20_11-05-09.mp4");
        assert_eq!(output_filename(&dt, "bmp"), "RecKit-2026-12-20_11-05-09.bmp");
    }
}

#[cfg(test)]
mod reckit_shape_tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("reckit-{}-{}.txt", tag, std::process::id()))
    }

    #[test]
    fn camera_shape_and_viewer_size_round_trip() {
        for (shape, key) in [
            (ViewShape::Rectangle, "rectangle"),
            (ViewShape::Circle, "circle"),
            (ViewShape::Ellipse, "oval"),
        ] {
            let tmp = temp_file(key);
            let mut s = Settings::default();
            s.camera_view_shape = shape;
            s.camera_width = 300;
            s.camera_height = if shape == ViewShape::Circle { 300 } else { 420 };
            s.normalize_camera_view();
            s.save_to(&tmp).unwrap();
            let text = fs::read_to_string(&tmp).unwrap();
            assert!(text.contains(&format!("camera_shape={}
", key)), "{}", text);
            let loaded = Settings::load_from(&tmp).unwrap();
            assert_eq!(loaded.camera_view_shape, shape);
            assert_eq!(loaded.camera_width, 300);
            assert_eq!(loaded.camera_height, if shape == ViewShape::Circle { 300 } else { 420 });
            let _ = fs::remove_file(&tmp);
        }
    }

    #[test]
    fn legacy_camera_keys_migrate_to_viewer_size() {
        let tmp = temp_file("legacy-shape");
        fs::write(&tmp, "camera_view_shape=Ellipse
camera_window_size=320
").unwrap();
        let loaded = Settings::load_from(&tmp).unwrap();
        assert_eq!(loaded.camera_view_shape, ViewShape::Ellipse);
        assert_eq!(loaded.camera_view_shape.as_str(), "Oval");
        assert_eq!((loaded.camera_width, loaded.camera_height), (320, 240));
        fs::write(&tmp, "camera_shape=circle
camera_width=260
camera_height=200
").unwrap();
        let loaded = Settings::load_from(&tmp).unwrap();
        assert_eq!(loaded.camera_view_shape, ViewShape::Circle);
        assert_eq!((loaded.camera_width, loaded.camera_height), (260, 260));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn legacy_settings_folder_is_copied_once() {
        let base = std::env::temp_dir().join(format!("reckit-migrate-{}", std::process::id()));
        let legacy = base.join("vokoscreenng-rust");
        let new_dir = base.join("RecKit");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("settings.txt"), "camera_on=true
").unwrap();
        fs::write(legacy.join("camera_background.ref"), [1u8, 2, 3]).unwrap();
        assert!(migrate_settings_dir_from(&legacy, &new_dir));
        assert_eq!(fs::read_to_string(new_dir.join("settings.txt")).unwrap(), "camera_on=true
");
        assert_eq!(fs::read(new_dir.join("camera_background.ref")).unwrap(), vec![1u8, 2, 3]);
        fs::write(new_dir.join("settings.txt"), "camera_on=false
").unwrap();
        assert!(!migrate_settings_dir_from(&legacy, &new_dir));
        assert_eq!(fs::read_to_string(new_dir.join("settings.txt")).unwrap(), "camera_on=false
");
        assert!(legacy.join("settings.txt").exists());
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod zoom_settings_tests {
    use super::*;

    #[test]
    fn camera_zoom_defaults_round_trips_and_clamps() {
        assert_eq!(Settings::default().camera_zoom, 60);
        let tmp = std::env::temp_dir().join(format!("reckit-zoom-{}.txt", std::process::id()));
        let mut s = Settings::default();
        s.camera_zoom = 135;
        s.save_to(&tmp).unwrap();
        let text = fs::read_to_string(&tmp).unwrap();
        assert!(text.contains("camera_zoom=135
"), "{}", text);
        assert_eq!(Settings::load_from(&tmp).unwrap().camera_zoom, 135);
        fs::write(&tmp, "camera_on=true
").unwrap();
        assert_eq!(Settings::load_from(&tmp).unwrap().camera_zoom, 60);
        fs::write(&tmp, "camera_zoom=10
").unwrap();
        assert_eq!(Settings::load_from(&tmp).unwrap().camera_zoom, 15);
        fs::write(&tmp, "camera_zoom=900
").unwrap();
        assert_eq!(Settings::load_from(&tmp).unwrap().camera_zoom, 250);
        let _ = fs::remove_file(&tmp);
    }
}
