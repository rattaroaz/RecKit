use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, RichText};
use egui::{CentralPanel, ComboBox, SidePanel, Slider, TopBottomPanel};

use crate::area_overlay::{self, AreaOverlayHandle};
use crate::camera::{self, CameraPreviewHandle};
use crate::capture::{self, CaptureTarget, MonitorInfo, WindowInfo};
use crate::encode;
use crate::recorder::{self, Command, Event, RecorderHandle, RecorderState};
use crate::settings::{
    clamp_area_rect, AudioCodec, CameraCorner, CAMERA_VIEW_MIN, CaptureMode, Container, MagnifierShape, Settings,
    SnapshotFormat, VideoCodec, ViewShape, X264_PRESETS,
};
use crate::snapshot;
use crate::visual_aids::{
    CountdownOverlayHandle, GlobalHotkeyHandle, HotkeyAction, MagnifierHandle,
};

const ACCENT: Color32 = Color32::from_rgb(0x3D, 0xAE, 0xE9);
const GREEN: Color32 = Color32::from_rgb(0x2E, 0xBD, 0x59);
const RED: Color32 = Color32::from_rgb(0xE5, 0x39, 0x35);
const AMBER: Color32 = Color32::from_rgb(0xF5, 0xA6, 0x23);

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Screencast,
    Audio,
    Video,
    Camera,
    Snapshot,
    TimersTools,
    Recordings,
    Log,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::Screencast => "Screencast",
            Tab::Audio => "Audio",
            Tab::Video => "Video",
            Tab::Camera => "Camera",
            Tab::Snapshot => "Snapshot",
            Tab::TimersTools => "Timers & Tools",
            Tab::Recordings => "Recordings",
            Tab::Log => "Log",
        }
    }
    fn all() -> [Tab; 8] {
        [
            Tab::Screencast,
            Tab::Audio,
            Tab::Video,
            Tab::Camera,
            Tab::Snapshot,
            Tab::TimersTools,
            Tab::Recordings,
            Tab::Log,
        ]
    }
}

struct RecordingEntry {
    path: PathBuf,
    name: String,
    size_bytes: u64,
    modified_secs: u64,
}

pub struct RecKitApp {
    settings: Settings,
    tab: Tab,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    selected_window: Option<isize>,
    audio_devices: Vec<String>,
    cameras: Vec<String>,
    ffmpeg_path: Option<PathBuf>,
    ffmpeg_encoders: Vec<String>,
    encoder_label: String,

    area_overlay: AreaOverlayHandle,
    area_overlay_ver: u64,
    draw_region_rx: Option<Receiver<Option<(i32, i32, i32, i32)>>>,
    pick_window_rx: Option<Receiver<Option<isize>>>,

    magnifier: MagnifierHandle,
    countdown_overlay: CountdownOverlayHandle,
    global_hotkeys: GlobalHotkeyHandle,
    camera_preview: Option<CameraPreviewHandle>,

    recorder: Option<RecorderHandle>,
    state: RecorderState,
    countdown: u32,
    elapsed: Duration,
    frame_count: u32,
    last_saved: Option<PathBuf>,
    last_snapshot: Option<PathBuf>,
    status_note: String,
    log: Vec<String>,
    dirty: bool,
    snapshot_busy: bool,
    confirm_delete: Option<PathBuf>,
}

impl RecKitApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let mut settings = Settings::load();
        let monitors = capture::enumerate_monitors();
        let windows = capture::enumerate_windows();
        let selected_window = windows.first().map(|w| w.hwnd);
        let audio_devices = recorder::enumerate_audio_devices();
        let cameras = recorder::enumerate_cameras();
        let ffmpeg_path = recorder::find_ffmpeg();
        let ffmpeg_encoders = recorder::probe_ffmpeg_encoders();
        let encoder_choice = encode::resolve_runtime_encoder(&settings);

        if settings.audio_device.is_empty() {
            if let Some(first) = audio_devices.first() {
                settings.audio_device = first.clone();
            }
        }
        if settings.camera_device.is_empty() {
            if let Some(first) = cameras.first() {
                settings.camera_device = first.clone();
            }
        }

        let area_overlay =
            AreaOverlayHandle::new(settings.area_x, settings.area_y, settings.area_w, settings.area_h);
        if settings.capture_mode == CaptureMode::Area {
            area_overlay.set_visible(true);
        }

        let magnifier = MagnifierHandle::new();
        magnifier.update(
            settings.magnifier_on,
            settings.magnifier_size,
            settings.magnifier_zoom,
            settings.magnifier_shape,
        );

        let countdown_overlay = CountdownOverlayHandle::new();
        let global_hotkeys = GlobalHotkeyHandle::start();

        let mut log = Vec::new();
        if global_hotkeys.registered {
            log.push("Global hotkeys registered: Ctrl+Shift+F10 (Start/Stop), F11 (Pause), F12 (Snapshot).".to_string());
        } else {
            log.push("Global hotkeys unavailable (already claimed by another app).".to_string());
        }
        let probed = capture::probe_capture_backend(settings.capture_mode == CaptureMode::Window);
        log.push(format!("Active encoder: {}", encoder_choice.label));
        log.push(format!("Capture backend: {}", probed.display_label()));

        Self {
            settings,
            tab: Tab::Screencast,
            monitors,
            windows,
            selected_window,
            audio_devices,
            cameras,
            ffmpeg_path,
            ffmpeg_encoders,
            encoder_label: encoder_choice.label,
            area_overlay,
            area_overlay_ver: 0,
            draw_region_rx: None,
            pick_window_rx: None,
            magnifier,
            countdown_overlay,
            global_hotkeys,
            camera_preview: None,
            recorder: None,
            state: RecorderState::Ready,
            countdown: 0,
            elapsed: Duration::ZERO,
            frame_count: 0,
            last_saved: None,
            last_snapshot: None,
            status_note: String::new(),
            log,
            dirty: false,
            snapshot_busy: false,
            confirm_delete: None,
        }
    }

    fn refresh_encoder_label(&mut self) {
        let choice = encode::resolve_runtime_encoder(&self.settings);
        self.encoder_label = choice.label;
    }

    fn log_line(&mut self, msg: impl Into<String>) {
        let text = msg.into();
        self.status_note = text.clone();
        self.log.push(text);
        if self.log.len() > 500 {
            self.log.remove(0);
        }
    }

    fn save_settings(&mut self) {
        match self.settings.save() {
            Ok(()) => self.log_line("Settings saved."),
            Err(e) => self.log_line(format!("Settings save failed: {e}")),
        }
        self.dirty = false;
    }

    fn refresh_monitors(&mut self) {
        self.monitors = capture::enumerate_monitors();
        if self.settings.monitor_index >= self.monitors.len() {
            self.settings.monitor_index = 0;
        }
    }

    fn refresh_windows(&mut self) {
        self.windows = capture::enumerate_windows();
        if let Some(sel) = self.selected_window {
            if !self.windows.iter().any(|w| w.hwnd == sel) {
                self.selected_window = self.windows.first().map(|w| w.hwnd);
            }
        } else {
            self.selected_window = self.windows.first().map(|w| w.hwnd);
        }
    }

    fn refresh_devices(&mut self) {
        self.audio_devices = recorder::enumerate_audio_devices();
        if !self.audio_devices.iter().any(|d| d == &self.settings.audio_device) {
            self.settings.audio_device = self.audio_devices.first().cloned().unwrap_or_default();
        }
        self.cameras = recorder::enumerate_cameras();
        if !self.cameras.iter().any(|d| d == &self.settings.camera_device) {
            self.settings.camera_device = self.cameras.first().cloned().unwrap_or_default();
        }
    }

    fn target_for_mode(&self, mode: CaptureMode) -> CaptureTarget {
        match mode {
            CaptureMode::Fullscreen => CaptureTarget::Fullscreen(self.settings.monitor_index),
            CaptureMode::Window => CaptureTarget::Window(self.selected_window),
            CaptureMode::Area => {
                let (x, y, w, h) = clamp_area_rect(
                    self.settings.area_x,
                    self.settings.area_y,
                    self.settings.area_w,
                    self.settings.area_h,
                );
                CaptureTarget::Area { x, y, w, h }
            }
        }
    }


    fn set_capture_mode(&mut self, mode: CaptureMode) {
        self.settings.capture_mode = mode;
        match mode {
            CaptureMode::Fullscreen => {
                self.refresh_monitors();
                self.area_overlay.set_visible(false);
            }
            CaptureMode::Window => {
                self.refresh_windows();
                self.area_overlay.set_visible(false);
            }
            CaptureMode::Area => {
                let (cx, cy, cw, ch) = clamp_area_rect(
                    self.settings.area_x,
                    self.settings.area_y,
                    self.settings.area_w,
                    self.settings.area_h,
                );
                self.settings.area_x = cx;
                self.settings.area_y = cy;
                self.settings.area_w = cw;
                self.settings.area_h = ch;
                self.area_overlay.set_rect_from_ui(cx, cy, cw, ch);
                self.area_overlay.set_visible(true);
            }
        }
        self.dirty = true;
        let _ = self.settings.save();
        let desc = self.active_target_description();
        self.log_line(format!("Target set: {}", desc));
    }

    fn active_target_description(&self) -> String {
        match self.settings.capture_mode {
            CaptureMode::Fullscreen => {
                if let Some(m) = self.monitors.get(self.settings.monitor_index).or_else(|| self.monitors.first()) {
                    format!("Fullscreen — {} ({}x{} @ {},{})", m.name, m.width, m.height, m.x, m.y)
                } else {
                    "Fullscreen — Primary Monitor".to_string()
                }
            }
            CaptureMode::Window => {
                if let Some(w) = self.selected_window.and_then(|h| self.windows.iter().find(|w| w.hwnd == h)) {
                    format!("Window — {} ({}x{})", w.title, w.width, w.height)
                } else {
                    "Window — (select a target window)".to_string()
                }
            }
            CaptureMode::Area => {
                let (x, y, w, h) = clamp_area_rect(
                    self.settings.area_x,
                    self.settings.area_y,
                    self.settings.area_w,
                    self.settings.area_h,
                );
                format!("Area — {}x{} @ ({}, {})", w, h, x, y)
            }
        }
    }

    /// Adopt a size the user set by dragging the floating viewer's rim.
    fn poll_camera_user_resize(&mut self) {
        let Some(size) = self.camera_preview.as_ref().and_then(|c| c.take_user_size()) else {
            return;
        };
        self.settings.camera_width = size.0.max(0) as u32;
        self.settings.camera_height = size.1.max(0) as u32;
        self.settings.normalize_camera_view();
        self.dirty = true;
        let _ = self.settings.save();
    }

    /// Shrink the viewer to the zoomed camera frame if it no longer fits.
    fn clamp_camera_view_to_zoom(&mut self) {
        self.settings.normalize_camera_view();
        let (src_w, src_h) = camera::parse_camera_resolution(&self.settings.camera_resolution).unwrap_or((640, 480));
        let (cw, ch) = camera::clamp_viewer_size(
            self.settings.camera_view_shape,
            self.settings.camera_width as i32,
            self.settings.camera_height as i32,
            self.settings.camera_zoom,
            src_w,
            src_h,
        );
        self.settings.camera_width = cw as u32;
        self.settings.camera_height = ch as u32;
        self.settings.normalize_camera_view();
    }

    /// Adopt a zoom the user set with the mouse wheel over the floating viewer.
    fn poll_camera_user_zoom(&mut self) {
        let Some(zoom) = self.camera_preview.as_ref().and_then(|c| c.take_user_zoom()) else {
            return;
        };
        self.settings.camera_zoom = zoom.clamp(15, 250);
        self.clamp_camera_view_to_zoom();
        self.dirty = true;
        let _ = self.settings.save();
    }

    fn sync_camera_preview(&mut self, snap_to_corner: bool) {
        if !self.settings.camera_on {
            if let Some(cam) = self.camera_preview.take() {
                cam.stop();
                self.log_line("Camera preview closed.");
            }
            return;
        }

        let dev = if !self.settings.camera_device.trim().is_empty() {
            self.settings.camera_device.trim().to_string()
        } else if let Some(first) = self.cameras.first() {
            self.settings.camera_device = first.clone();
            first.clone()
        } else {
            self.log_line("No webcam detected.");
            self.settings.camera_on = false;
            return;
        };

        self.settings.normalize_camera_view();
        let (src_w, src_h) = camera::parse_camera_resolution(&self.settings.camera_resolution).unwrap_or((640, 480));
        let (cw, ch) = camera::clamp_viewer_size(
            self.settings.camera_view_shape,
            self.settings.camera_width as i32,
            self.settings.camera_height as i32,
            self.settings.camera_zoom,
            src_w,
            src_h,
        );
        if (cw, ch) != (self.settings.camera_width as i32, self.settings.camera_height as i32) {
            self.settings.camera_width = cw as u32;
            self.settings.camera_height = ch as u32;
            self.settings.normalize_camera_view();
            self.dirty = true;
        }
        let mon = self
            .monitors
            .get(self.settings.monitor_index)
            .or_else(|| self.monitors.first());
        let (mx, my, mw, mh) = mon
            .map(|m| (m.x, m.y, m.width, m.height))
            .unwrap_or((0, 0, 1920, 1080));
        let (cx, cy) = camera::corner_position(mx, my, mw, mh, cw, ch, self.settings.camera_corner);

        // If already running with same device, update live without restarting ffmpeg
        if let Some(existing) = self.camera_preview.as_ref() {
            if existing.device() == dev && existing.resolution() == self.settings.camera_resolution {
                existing.update_style(
                    cw,
                    ch,
                    self.settings.camera_view_shape,
                    self.settings.camera_mirror_horizontal,
                    self.settings.camera_mirror_vertical,
                );
                existing.set_zoom(self.settings.camera_zoom);
                existing.set_key_options(
                    self.settings.camera_remove_background,
                    self.settings.camera_bg_tolerance,
                    self.settings.camera_bg_edge_smoothing,
                );
                existing.set_capture_options(
                    self.settings.camera_bg_capture_delay_secs,
                    self.settings.camera_bg_show_border_when_keyed,
                );
                if snap_to_corner {
                    existing.move_to(cx, cy, cw, ch);
                }
                return;
            }
        }

        // Device changed or starting fresh: stop old preview first so DirectShow device is freed
        if let Some(old) = self.camera_preview.take() {
            old.stop();
        }
        let Some(ffmpeg) = self.ffmpeg_path.clone().or_else(recorder::find_ffmpeg) else {
            self.log_line("ffmpeg not found; cannot open Camera preview.");
            self.settings.camera_on = false;
            return;
        };
        match CameraPreviewHandle::start(
            ffmpeg,
            dev.clone(),
            cx,
            cy,
            cw,
            ch,
            self.settings.camera_view_shape,
            self.settings.camera_mirror_horizontal,
            self.settings.camera_mirror_vertical,
            self.settings.camera_remove_background,
            self.settings.camera_bg_tolerance,
            self.settings.camera_bg_edge_smoothing,
            &self.settings.camera_resolution,
        ) {
            Ok(h) => {
                h.set_zoom(self.settings.camera_zoom);
                h.set_capture_options(
                    self.settings.camera_bg_capture_delay_secs,
                    self.settings.camera_bg_show_border_when_keyed,
                );
                self.camera_preview = Some(h);
                self.log_line(format!("Live camera window opened: {} (drag anywhere to position)", dev));
            }
            Err(e) => {
                self.log_line(format!("Camera preview failed: {}", e));
                self.settings.camera_on = false;
            }
        }
    }

    fn bring_selected_window_to_front(&mut self) {
        #[cfg(windows)]
        if let Some(hwnd_raw) = self.selected_window {
            use std::ffi::c_void;
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{SetForegroundWindow, ShowWindow, SW_RESTORE};
            let hwnd = HWND(hwnd_raw as *mut c_void);
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    fn start_recording(&mut self, ctx: &egui::Context) {
        if self.recorder.is_some() {
            return;
        }
        if self.settings.capture_mode == CaptureMode::Window {
            let still_valid = self
                .selected_window
                .and_then(capture::window_rect)
                .is_some();
            if !still_valid {
                self.refresh_windows();
            }
            if self.selected_window.is_none() {
                self.log_line("No visible target window found.");
                return;
            }
        }
        if self.settings.capture_mode == CaptureMode::Area {
            let (x, y, w, h) = clamp_area_rect(
                self.settings.area_x,
                self.settings.area_y,
                self.settings.area_w,
                self.settings.area_h,
            );
            self.settings.area_x = x;
            self.settings.area_y = y;
            self.settings.area_w = w;
            self.settings.area_h = h;
            self.area_overlay.set_rect_from_ui(x, y, w, h);
            self.area_overlay.set_recording(true);
        } else {
            self.area_overlay.set_visible(false);
        }

        let handle = recorder::spawn_recorder(self.settings.clone(), self.selected_window);
        recorder::send_command(&handle, Command::Start);
        self.recorder = Some(handle);
        self.state = if self.settings.start_at_enabled {
            RecorderState::Scheduled
        } else if self.settings.countdown_seconds > 0 {
            RecorderState::Countdown
        } else {
            RecorderState::Recording
        };
        self.countdown = self.settings.countdown_seconds;
        self.elapsed = Duration::ZERO;
        self.frame_count = 0;
        if self.settings.minimized_when_recording_starts {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        self.log_line("Recording started.");
    }

    fn stop_recording(&mut self) {
        if let Some(h) = &self.recorder {
            recorder::send_command(h, Command::Stop);
        }
        self.countdown_overlay.set_digit(0);
        self.log_line("Stopping and saving...");
    }

    fn pause_recording(&mut self) {
        if let Some(h) = &self.recorder {
            recorder::send_command(h, Command::Pause);
        }
    }

    fn continue_recording(&mut self) {
        if let Some(h) = &self.recorder {
            recorder::send_command(h, Command::Continue);
        }
    }

    fn poll_async(&mut self, ctx: &egui::Context) {
        // 1) Sync changes dragged on the on-screen Area overlay back to UI
        if let Some((x, y, w, h)) = self.area_overlay.poll_rect_from_overlay(&mut self.area_overlay_ver) {
            self.settings.area_x = x;
            self.settings.area_y = y;
            self.settings.area_w = w;
            self.settings.area_h = h;
            self.dirty = true;
        }

        // 2) Poll interactive Draw Region result
        if let Some(rx) = &self.draw_region_rx {
            if let Ok(res) = rx.try_recv() {
                self.draw_region_rx = None;
                if let Some((x, y, w, h)) = res {
                    self.settings.capture_mode = CaptureMode::Area;
                    self.settings.area_x = x;
                    self.settings.area_y = y;
                    self.settings.area_w = w;
                    self.settings.area_h = h;
                    self.area_overlay.set_rect_from_ui(x, y, w, h);
                    self.area_overlay.set_visible(true);
                    self.dirty = true;
                    self.log_line(format!("Area selected: {}x{} at ({}, {})", w, h, x, y));
                } else {
                    self.log_line("Area draw cancelled.");
                }
            }
        }

        // 3) Poll interactive Pick Window result
        if let Some(rx) = &self.pick_window_rx {
            if let Ok(res) = rx.try_recv() {
                self.pick_window_rx = None;
                if let Some(hwnd) = res {
                    self.refresh_windows();
                    self.settings.capture_mode = CaptureMode::Window;
                    self.selected_window = Some(hwnd);
                    self.area_overlay.set_visible(false);
                    self.dirty = true;
                    if let Some(w) = self.windows.iter().find(|w| w.hwnd == hwnd) {
                        self.log_line(format!("Picked window: {} ({}x{})", w.title, w.width, w.height));
                    } else {
                        self.log_line(format!("Picked window HWND 0x{:X}", hwnd));
                    }
                } else {
                    self.log_line("Window pick cancelled.");
                }
            }
        }

        // 4) Poll Global Win32 Hotkeys
        for action in self.global_hotkeys.drain() {
            match action {
                HotkeyAction::StartStop => {
                    if self.state == RecorderState::Ready {
                        self.start_recording(ctx);
                    } else if matches!(
                        self.state,
                        RecorderState::Scheduled
                            | RecorderState::Countdown
                            | RecorderState::Recording
                            | RecorderState::Paused
                    ) {
                        self.stop_recording();
                    }
                }
                HotkeyAction::PauseContinue => {
                    if self.state == RecorderState::Recording {
                        self.pause_recording();
                    } else if self.state == RecorderState::Paused {
                        self.continue_recording();
                    }
                }
                HotkeyAction::Snapshot => {
                    self.take_snapshot(self.settings.snapshot_capture_mode);
                }
            }
        }

        // 5) Poll Recorder thread events
        let Some(h) = &self.recorder else { return };
        let events = recorder::drain_events(h);
        for ev in events {
            match ev {
                Event::State(s) => {
                    self.state = s;
                    if s == RecorderState::Ready {
                        self.countdown_overlay.set_digit(0);
                        self.area_overlay.set_recording(false);
                        if let Some(h) = self.recorder.take() {
                            if let Some(j) = h.join {
                                let _ = j.join();
                            }
                        }
                        if self.settings.minimized_when_recording_starts {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                        }
                    }
                }
                Event::Countdown(n) => {
                    self.countdown = n;
                    self.countdown_overlay.set_digit(n);
                }
                Event::Elapsed(d) => self.elapsed = d,
                Event::FrameCount(n) => self.frame_count = n,
                Event::Saved(p) => {
                    self.last_saved = Some(p.clone());
                    self.log_line(format!("Saved: {}", p.display()));
                }
                Event::Message(m) => self.log_line(m),
            }
        }
    }

    fn take_snapshot(&mut self, mode: CaptureMode) {
        if self.snapshot_busy {
            return;
        }
        self.snapshot_busy = true;
        let wait = self.settings.snapshot_wait_seconds;
        if wait > 0 {
            std::thread::sleep(Duration::from_secs(wait as u64));
        }
        let target = self.target_for_mode(mode);
        match capture::capture(&target, self.settings.record_mouse_cursor) {
            Ok(frame) => {
                let mut clip_note = "";
                if self.settings.snapshot_copy_clipboard {
                    if snapshot::copy_frame_to_clipboard(&frame).is_ok() {
                        clip_note = " (copied to clipboard)";
                    }
                }
                match snapshot::save_snapshot(
                    &frame,
                    &self.settings.snapshot_folder,
                    self.settings.snapshot_format,
                ) {
                    Ok(p) => {
                        self.last_snapshot = Some(p.clone());
                        self.log_line(format!("Snapshot saved: {}{}", p.display(), clip_note));
                    }
                    Err(e) => self.log_line(format!("Snapshot failed: {e}")),
                }
            }
            Err(e) => self.log_line(format!("Capture failed: {}", e.0)),
        }
        self.snapshot_busy = false;
    }

    fn browse_folder(&mut self, which: FolderKind) {
        let current = match which {
            FolderKind::Video => self.settings.video_folder.clone(),
            FolderKind::Snapshot => self.settings.snapshot_folder.clone(),
        };
        if let Some(dir) = rfd::FileDialog::new().set_directory(&current).pick_folder() {
            match which {
                FolderKind::Video => self.settings.video_folder = dir,
                FolderKind::Snapshot => self.settings.snapshot_folder = dir,
            }
            self.dirty = true;
        }
    }

    fn open_folder(&mut self, folder: &PathBuf) {
        if let Err(e) = std::process::Command::new("explorer").arg(folder).spawn() {
            self.log_line(format!("Open folder failed: {e}"));
        }
    }

    fn reveal_in_explorer(&mut self, path: &PathBuf) {
        let arg = format!("/select,{}", path.display());
        if let Err(e) = std::process::Command::new("explorer").arg(arg).spawn() {
            self.log_line(format!("Show in Explorer failed: {e}"));
        }
    }

    fn open_file(&mut self, path: &PathBuf) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut cmd = std::process::Command::new("rundll32");
            cmd.arg("url.dll,FileProtocolHandler")
                .arg(path)
                .creation_flags(0x08000000);
            if let Err(e) = cmd.spawn() {
                self.log_line(format!("Open file failed: {e}"));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = std::process::Command::new("xdg-open").arg(path).spawn();
        }
    }

    fn list_recordings(&self) -> Vec<RecordingEntry> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.settings.video_folder) {
            for e in rd.flatten() {
                let p = e.path();
                if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                    let ext = ext.to_ascii_lowercase();
                    if matches!(ext.as_str(), "mp4" | "mkv" | "webm" | "mov" | "avi" | "gif") {
                        let meta = e.metadata().ok();
                        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                        let modified_secs = meta
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let name = p
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        out.push(RecordingEntry {
                            path: p,
                            name,
                            size_bytes,
                            modified_secs,
                        });
                    }
                }
            }
        }
        out.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs).then_with(|| b.name.cmp(&a.name)));
        out
    }

    fn start_draw_region(&mut self) {
        if self.draw_region_rx.is_some() {
            return;
        }
        self.area_overlay.set_visible(false);
        let (tx, rx) = mpsc::channel();
        self.draw_region_rx = Some(rx);
        self.log_line("Click and drag on screen to select an area (Esc to cancel)...");
        std::thread::spawn(move || {
            let res = area_overlay::draw_region_interactive();
            let _ = tx.send(res);
        });
    }

    fn start_pick_window(&mut self) {
        if self.pick_window_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.pick_window_rx = Some(rx);
        self.log_line("Click any window on screen to select it (Esc to cancel)...");
        std::thread::spawn(move || {
            let res = area_overlay::pick_window_interactive();
            let _ = tx.send(res);
        });
    }
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

fn format_age(modified_secs: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let diff = now.saturating_sub(modified_secs);
    if diff < 60 {
        format!("{}s ago", diff)
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86400)
    }
}

fn monitor_label(m: &MonitorInfo) -> String {
    let pos = if m.primary {
        "Primary"
    } else if m.x < 0 {
        "Left"
    } else if m.x > 0 {
        "Right"
    } else {
        "Secondary"
    };
    format!(
        "Monitor {}: {} [{} {}x{} at {},{}]",
        m.index + 1,
        m.name,
        pos,
        m.width,
        m.height,
        m.x,
        m.y
    )
}

enum FolderKind {
    Video,
    Snapshot,
}

impl eframe::App for RecKitApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_async(ctx);
        self.poll_camera_user_resize();
        self.poll_camera_user_zoom();

        // Keep repainting regularly so overlay drags, global hotkeys, and recording counters update live.
        let interval = if self.recorder.is_some()
            || self.area_overlay.is_visible()
            || self.draw_region_rx.is_some()
            || self.pick_window_rx.is_some()
        {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(250)
        };
        ctx.request_repaint_after(interval);

        // Left Sidebar Navigation
        SidePanel::left("sidebar")
            .resizable(false)
            .default_width(155.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.heading(RichText::new("RecKit").color(ACCENT));
                ui.label(RichText::new("Rust v0.4.0").weak().small());
                ui.separator();
                for t in Tab::all() {
                    let selected = self.tab == t;
                    let text = RichText::new(t.label())
                        .color(if selected { ACCENT } else { Color32::LIGHT_GRAY });
                    if ui.selectable_label(selected, text).clicked() {
                        self.tab = t;
                    }
                }
                ui.separator();
                if ui.button("Save settings").clicked() {
                    self.save_settings();
                }
            });

        // Status bar (bottom-most)
        TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let (state_label, state_color) = match self.state {
                    RecorderState::Ready => ("Ready", ACCENT),
                    RecorderState::Scheduled => ("Scheduled", AMBER),
                    RecorderState::Countdown => ("Countdown", AMBER),
                    RecorderState::Recording => ("REC", RED),
                    RecorderState::Paused => ("Paused", AMBER),
                    RecorderState::Stopping => ("Saving...", ACCENT),
                };
                ui.label(RichText::new(state_label).color(state_color).strong());
                ui.separator();
                ui.label(format!(
                    "Elapsed: {:02}:{:02}",
                    self.elapsed.as_secs() / 60,
                    self.elapsed.as_secs() % 60
                ));
                ui.label(format!("Frames: {}", self.frame_count));
                ui.separator();
                if !self.status_note.is_empty() {
                    ui.label(&self.status_note);
                } else if let Some(p) = &self.last_saved {
                    ui.label(format!("Last: {}", p.display()));
                }
            });
        });

        // Persistent recording controls bar (always visible on every tab)
        TopBottomPanel::bottom("controls").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let is_ready = self.state == RecorderState::Ready;
                let is_active = matches!(
                    self.state,
                    RecorderState::Scheduled
                        | RecorderState::Countdown
                        | RecorderState::Recording
                        | RecorderState::Paused
                );
                let is_recording = self.state == RecorderState::Recording;
                let is_paused = self.state == RecorderState::Paused;

                let start_btn = egui::Button::new(RichText::new("Start").strong())
                    .min_size(egui::vec2(82.0, 28.0));
                if ui.add_enabled(is_ready, start_btn).clicked() {
                    self.start_recording(ctx);
                }

                let stop_btn = egui::Button::new(
                    RichText::new("Stop")
                        .strong()
                        .color(if is_active { Color32::WHITE } else { Color32::GRAY }),
                )
                .fill(if is_active {
                    Color32::from_rgb(0xC6, 0x28, 0x28)
                } else {
                    ui.visuals().widgets.inactive.weak_bg_fill
                })
                .min_size(egui::vec2(82.0, 28.0));
                if ui.add_enabled(is_active, stop_btn).clicked() {
                    self.stop_recording();
                }

                if ui
                    .add_enabled(is_recording, egui::Button::new("Pause").min_size(egui::vec2(68.0, 28.0)))
                    .clicked()
                {
                    self.pause_recording();
                }
                if ui
                    .add_enabled(is_paused, egui::Button::new("Continue").min_size(egui::vec2(74.0, 28.0)))
                    .clicked()
                {
                    self.continue_recording();
                }
                ui.separator();
                if ui
                    .add_enabled(
                        self.last_saved.is_some(),
                        egui::Button::new("Play Last").min_size(egui::vec2(78.0, 28.0)),
                    )
                    .clicked()
                {
                    if let Some(p) = self.last_saved.clone() {
                        self.open_file(&p);
                    }
                }
                if ui
                    .add(egui::Button::new("Open Folder").min_size(egui::vec2(92.0, 28.0)))
                    .clicked()
                {
                    let f = self.settings.video_folder.clone();
                    self.open_folder(&f);
                }
            });
            ui.add_space(4.0);
        });

        // Central Tab Content
        CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| match self.tab {
                    Tab::Screencast => self.screencast_page(ui),
                    Tab::Audio => self.audio_page(ui),
                    Tab::Video => self.video_page(ui),
                    Tab::Camera => self.camera_page(ui),
                    Tab::Snapshot => self.snapshot_page(ui),
                    Tab::TimersTools => self.timers_tools_page(ui),
                    Tab::Recordings => self.recordings_page(ui),
                    Tab::Log => self.log_page(ui),
                });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.area_overlay.set_visible(false);
        if let Some(cam) = self.camera_preview.take() {
            cam.stop();
        }
        self.magnifier.update(false, 220, 2, MagnifierShape::Circle);
        self.countdown_overlay.set_digit(0);
        if let Some(h) = self.recorder.take() {
            recorder::send_command(&h, Command::Stop);
            if let Some(j) = h.join {
                let _ = j.join();
            }
        }
        if self.dirty {
            let _ = self.settings.save();
        }
    }
}

impl RecKitApp {
    fn screencast_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Screencast");
        ui.separator();

        ui.label(RichText::new("Capture mode").strong());
        ui.horizontal(|ui| {
            for mode in [CaptureMode::Fullscreen, CaptureMode::Window, CaptureMode::Area] {
                let selected = self.settings.capture_mode == mode;
                let btn = egui::Button::new(
                    RichText::new(mode.as_str())
                        .strong()
                        .color(if selected { Color32::WHITE } else { Color32::LIGHT_GRAY }),
                )
                .fill(if selected {
                    ACCENT
                } else {
                    ui.visuals().widgets.inactive.weak_bg_fill
                })
                .min_size(egui::vec2(104.0, 28.0));
                if ui.add(btn).clicked() {
                    self.set_capture_mode(mode);
                }
            }
        });
        ui.add_space(4.0);
        ui.label(RichText::new(format!("Active target: {}", self.active_target_description())).color(ACCENT));

        ui.add_space(6.0);
        match self.settings.capture_mode {
            CaptureMode::Fullscreen => {
                ui.horizontal(|ui| {
                    ui.label("Monitor");
                    if ui.button("Refresh").clicked() {
                        self.refresh_monitors();
                    }
                });
                let names: Vec<String> = self.monitors.iter().map(monitor_label).collect();
                let mut idx = self.settings.monitor_index;
                ComboBox::from_id_salt("monitor_combo")
                    .selected_text(names.get(idx).cloned().unwrap_or_else(|| "Primary".to_string()))
                    .width(460.0)
                    .show_ui(ui, |ui| {
                        for (i, n) in names.iter().enumerate() {
                            ui.selectable_value(&mut idx, i, n);
                        }
                    });
                if idx != self.settings.monitor_index {
                    self.settings.monitor_index = idx;
                    self.dirty = true;
                    let _ = self.settings.save();
                    let desc = self.active_target_description();
                    self.log_line(format!("Target set: {}", desc));
                }
            }
            CaptureMode::Window => {
                ui.horizontal(|ui| {
                    ui.label("Target window");
                    if ui.button("Refresh").clicked() {
                        self.refresh_windows();
                    }
                    let picking = self.pick_window_rx.is_some();
                    if ui
                        .add_enabled(!picking, egui::Button::new(if picking { "Click a window..." } else { "Pick Window" }))
                        .clicked()
                    {
                        self.start_pick_window();
                    }
                    if ui.add_enabled(self.selected_window.is_some(), egui::Button::new("Bring to Front")).clicked() {
                        self.bring_selected_window_to_front();
                    }
                });
                let current_label = self
                    .selected_window
                    .and_then(|h| self.windows.iter().find(|w| w.hwnd == h))
                    .map(|w| format!("{} ({}x{})", w.title, w.width, w.height))
                    .unwrap_or_else(|| "No visible windows".to_string());
                let mut chosen = self.selected_window;
                ComboBox::from_id_salt("window_combo")
                    .selected_text(current_label)
                    .width(500.0)
                    .show_ui(ui, |ui| {
                        for w in &self.windows {
                            let label = format!("{} ({}x{})", w.title, w.width, w.height);
                            ui.selectable_value(&mut chosen, Some(w.hwnd), label);
                        }
                    });
                if chosen != self.selected_window {
                    self.selected_window = chosen;
                    let desc = self.active_target_description();
                    self.log_line(format!("Target set: {}", desc));
                }
            }
            CaptureMode::Area => {
                ui.horizontal(|ui| {
                    let showing = self.area_overlay.is_visible();
                    let label = if showing { "Hide Area Frame" } else { "Select Area (Show Frame)" };
                    if ui.button(RichText::new(label).color(GREEN).strong()).clicked() {
                        if !showing {
                            self.area_overlay.set_rect_from_ui(
                                self.settings.area_x,
                                self.settings.area_y,
                                self.settings.area_w,
                                self.settings.area_h,
                            );
                        }
                        self.area_overlay.set_visible(!showing);
                    }
                    let drawing = self.draw_region_rx.is_some();
                    if ui
                        .add_enabled(!drawing, egui::Button::new(if drawing { "Drag on screen..." } else { "Draw Region" }))
                        .clicked()
                    {
                        self.start_draw_region();
                    }
                    if ui.button("Reset").clicked() {
                        if let Some(m) = self.monitors.get(self.settings.monitor_index).or_else(|| self.monitors.first()) {
                            self.settings.area_w = 1280.min(m.width);
                            self.settings.area_h = 720.min(m.height);
                            self.settings.area_x = m.x + (m.width - self.settings.area_w) / 2;
                            self.settings.area_y = m.y + (m.height - self.settings.area_h) / 2;
                            self.area_overlay.set_rect_from_ui(
                                self.settings.area_x,
                                self.settings.area_y,
                                self.settings.area_w,
                                self.settings.area_h,
                            );
                            self.area_overlay.set_visible(true);
                            self.dirty = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let mut changed = false;
                    ui.label("X");
                    changed |= ui.add(egui::DragValue::new(&mut self.settings.area_x).range(-16384..=16384)).changed();
                    ui.label("Y");
                    changed |= ui.add(egui::DragValue::new(&mut self.settings.area_y).range(-16384..=16384)).changed();
                    ui.label("W");
                    changed |= ui.add(egui::DragValue::new(&mut self.settings.area_w).range(32..=7680)).changed();
                    ui.label("H");
                    changed |= ui.add(egui::DragValue::new(&mut self.settings.area_h).range(32..=4320)).changed();
                    if changed {
                        let (cx, cy, cw, ch) = clamp_area_rect(
                            self.settings.area_x,
                            self.settings.area_y,
                            self.settings.area_w,
                            self.settings.area_h,
                        );
                        self.settings.area_x = cx;
                        self.settings.area_y = cy;
                        self.settings.area_w = cw;
                        self.settings.area_h = ch;
                        self.area_overlay.set_rect_from_ui(cx, cy, cw, ch);
                        self.dirty = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Presets:");
                    for (label, pw, ph) in [("1280x720", 1280, 720), ("800x600", 800, 600), ("640x480", 640, 480)] {
                        if ui.button(label).clicked() {
                            if let Some(m) = self.monitors.get(self.settings.monitor_index).or_else(|| self.monitors.first()) {
                                self.settings.area_w = pw.min(m.width);
                                self.settings.area_h = ph.min(m.height);
                                self.settings.area_x = m.x + (m.width - self.settings.area_w) / 2;
                                self.settings.area_y = m.y + (m.height - self.settings.area_h) / 2;
                                self.area_overlay.set_rect_from_ui(
                                    self.settings.area_x,
                                    self.settings.area_y,
                                    self.settings.area_w,
                                    self.settings.area_h,
                                );
                                self.area_overlay.set_visible(true);
                                self.dirty = true;
                            }
                        }
                    }
                });
                ui.label(RichText::new("Tip: Drag the green frame's top bar to move or any edge/corner to resize. Border stays outside recorded pixels.").weak().small());
            }
        }

        ui.separator();
        if ui.checkbox(&mut self.settings.record_mouse_cursor, "Record mouse cursor").changed() {
            self.dirty = true;
        }
        if ui.add(Slider::new(&mut self.settings.countdown_seconds, 0..=10).text("Countdown (seconds)")).changed() {
            self.dirty = true;
        }

        ui.separator();
        ui.label(RichText::new("Output folder").strong());
        ui.horizontal(|ui| {
            ui.label(self.settings.video_folder.display().to_string());
            if ui.button("Browse...").clicked() {
                self.browse_folder(FolderKind::Video);
            }
            if ui.button("Open Folder").clicked() {
                let f = self.settings.video_folder.clone();
                self.open_folder(&f);
            }
        });

        ui.separator();
        ui.label(RichText::new("Quick summary").strong());
        let audio_desc = if self.settings.mute || (!self.settings.microphone && !self.settings.system_sound) {
            "Video only (muted)"
        } else if self.settings.microphone && self.settings.system_sound {
            "System Sound (WASAPI) + Microphone (mixed)"
        } else if self.settings.system_sound {
            "System Sound (WASAPI loopback)"
        } else {
            "Microphone"
        };
        ui.label(format!(
            "Target: {}  |  Format: {} / {} @ {} FPS (CRF {})  |  Audio: {}  |  Camera: {}",
            self.active_target_description(),
            self.settings.container.as_str(),
            self.settings.video_codec.as_str(),
            self.settings.fps,
            self.settings.x264_crf,
            audio_desc,
            if self.settings.camera_on { "On" } else { "Off" }
        ));
    }

    fn audio_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Audio");
        ui.separator();

        if ui.checkbox(&mut self.settings.system_sound, "System sound (WASAPI Loopback — desktop audio)").changed() {
            self.dirty = true;
        }
        if ui.checkbox(&mut self.settings.microphone, "Microphone (WASAPI)").changed() {
            self.dirty = true;
        }
        if self.settings.microphone {
            ui.horizontal(|ui| {
                ui.label("Microphone device:");
                let prev = self.settings.audio_device.clone();
                let label = if self.settings.audio_device.is_empty() {
                    "No microphone detected".to_string()
                } else {
                    self.settings.audio_device.clone()
                };
                ComboBox::from_id_salt("mic_combo")
                    .selected_text(label)
                    .width(360.0)
                    .show_ui(ui, |ui| {
                        for d in &self.audio_devices {
                            ui.selectable_value(&mut self.settings.audio_device, d.clone(), d);
                        }
                    });
                if self.settings.audio_device != prev {
                    self.dirty = true;
                }
                if ui.button("Refresh Devices").clicked() {
                    self.refresh_devices();
                    self.log_line(format!("Detected {} audio device(s).", self.audio_devices.len()));
                }
            });
        }
        if ui.checkbox(&mut self.settings.mute, "Mute all audio").changed() {
            self.dirty = true;
        }

        ui.separator();
        let prev_acodec = self.settings.audio_codec;
        ComboBox::from_label("Audio codec")
            .selected_text(self.settings.audio_codec.as_str())
            .show_ui(ui, |ui| {
                for c in AudioCodec::all() {
                    ui.selectable_value(&mut self.settings.audio_codec, c, c.as_str());
                }
            });
        if self.settings.audio_codec != prev_acodec {
            self.dirty = true;
        }
        ui.label(RichText::new("When both System Sound and Microphone are enabled, both tracks are mixed cleanly via ffmpeg amix.").weak().small());
    }

    fn video_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Video & Format");
        ui.separator();

        let prev_container = self.settings.container;
        ComboBox::from_label("Container")
            .selected_text(self.settings.container.as_str())
            .show_ui(ui, |ui| {
                for c in Container::all() {
                    ui.selectable_value(&mut self.settings.container, c, c.as_str());
                }
            });
        if self.settings.container != prev_container {
            self.dirty = true;
            self.refresh_encoder_label();
        }

        if self.settings.container == Container::Gif {
            ui.label(
                RichText::new("GIF export uses a two-pass palette; video codec and CRF do not apply.")
                    .color(Color32::from_rgb(0xD0, 0xD4, 0xDC)),
            );
        } else {
            let prev_vcodec = self.settings.video_codec;
            ComboBox::from_label("Video codec")
                .selected_text(self.settings.video_codec.as_str())
                .show_ui(ui, |ui| {
                    for c in VideoCodec::all() {
                        ui.selectable_value(&mut self.settings.video_codec, c, c.as_str());
                    }
                });
            if self.settings.video_codec != prev_vcodec {
                self.dirty = true;
                self.refresh_encoder_label();
            }
        }

        ui.label(format!("Active encoder: {}", self.encoder_label));

        if self.settings.container != Container::Gif
            && matches!(self.settings.video_codec, VideoCodec::X264 | VideoCodec::Hevc)
        {
            let prev_preset = self.settings.x264_preset.clone();
            let preset_label = if self.settings.video_codec == VideoCodec::Hevc {
                "Encoder preset"
            } else {
                "x264 preset"
            };
            ComboBox::from_label(preset_label)
                .selected_text(&self.settings.x264_preset)
                .show_ui(ui, |ui| {
                    for p in X264_PRESETS {
                        ui.selectable_value(&mut self.settings.x264_preset, p.to_string(), *p);
                    }
                });
            if self.settings.x264_preset != prev_preset {
                self.dirty = true;
            }
        }

        if ui.add(Slider::new(&mut self.settings.fps, 5..=60).text("Frames per second (FPS)")).changed() {
            self.dirty = true;
        }
        if self.settings.container != Container::Gif
            && ui.add(Slider::new(&mut self.settings.x264_crf, 0..=51).text("Quality (CRF — lower is sharper)")).changed()
        {
            self.dirty = true;
        }

        ui.separator();
        ui.label(RichText::new("Frames are encoded live through the bundled FFmpeg. GIF export uses a two-pass palettegen/paletteuse pipeline. NVENC is used when an NVIDIA GPU is available, otherwise RecKit falls back to CPU encoding.").weak().small());
    }

    fn camera_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Camera (Live Floating Webcam Window)");
        ui.separator();

        if ui
            .checkbox(
                &mut self.settings.camera_on,
                "Show live floating Camera window (drag anywhere to position)",
            )
            .changed()
        {
            self.dirty = true;
            let _ = self.settings.save();
            self.sync_camera_preview(false);
        }

        if self.camera_preview.is_some() {
            ui.label(
                RichText::new("Live camera window is open — drag it anywhere on screen or resize its edges; recordings capture it right where you place it.")
                    .color(GREEN)
                    .small(),
            );
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Camera device:");
            let prev = self.settings.camera_device.clone();
            let label = if self.settings.camera_device.is_empty() {
                "No webcam detected".to_string()
            } else {
                self.settings.camera_device.clone()
            };
            ComboBox::from_id_salt("cam_combo")
                .selected_text(label)
                .width(340.0)
                .show_ui(ui, |ui| {
                    for d in &self.cameras {
                        ui.selectable_value(&mut self.settings.camera_device, d.clone(), d);
                    }
                });
            if self.settings.camera_device != prev {
                self.dirty = true;
                self.sync_camera_preview(false);
            }
            if ui.button("Refresh").clicked() {
                self.refresh_devices();
            }
        });

        ui.horizontal(|ui| {
            let prev_res = self.settings.camera_resolution.clone();
            ComboBox::from_label("Resolution")
                .selected_text(&self.settings.camera_resolution)
                .show_ui(ui, |ui| {
                    for r in camera::CAMERA_RESOLUTIONS {
                        ui.selectable_value(&mut self.settings.camera_resolution, r.to_string(), *r);
                    }
                });
            if self.settings.camera_resolution != prev_res {
                self.dirty = true;
                if let Some(cam) = self.camera_preview.as_ref() {
                    cam.clear_background();
                }
                self.sync_camera_preview(false);
            }
        });

        ui.horizontal(|ui| {
            let prev_corner = self.settings.camera_corner;
            ComboBox::from_label("Corner position")
                .selected_text(self.settings.camera_corner.as_str())
                .show_ui(ui, |ui| {
                    for c in CameraCorner::all() {
                        ui.selectable_value(&mut self.settings.camera_corner, c, c.as_str());
                    }
                });
            if self.settings.camera_corner != prev_corner {
                self.dirty = true;
                self.sync_camera_preview(true);
            }
            if ui
                .add_enabled(self.camera_preview.is_some(), egui::Button::new("Snap to Corner"))
                .clicked()
            {
                self.sync_camera_preview(true);
            }
        });

        let prev_shape = self.settings.camera_view_shape;
        ui.horizontal(|ui| {
            ui.label("Viewer Shape");
            ComboBox::from_id_salt("camera_viewer_shape")
                .selected_text(self.settings.camera_view_shape.as_str())
                .show_ui(ui, |ui| {
                    for s in [ViewShape::Rectangle, ViewShape::Circle, ViewShape::Ellipse] {
                        ui.selectable_value(&mut self.settings.camera_view_shape, s, s.as_str());
                    }
                });
        });
        if self.settings.camera_view_shape != prev_shape {
            if self.settings.camera_view_shape == ViewShape::Circle {
                let d = self.settings.camera_width.max(self.settings.camera_height);
                self.settings.camera_width = d;
                self.settings.camera_height = d;
            }
            self.settings.normalize_camera_view();
            self.dirty = true;
            let _ = self.settings.save();
            self.sync_camera_preview(false);
        }

        let (src_w, src_h) = camera::parse_camera_resolution(&self.settings.camera_resolution).unwrap_or((640, 480));
        let (max_w, max_h) = camera::max_viewer_size(
            self.settings.camera_view_shape,
            self.settings.camera_zoom,
            src_w,
            src_h,
        );
        let range_w = CAMERA_VIEW_MIN..=(max_w as u32).max(CAMERA_VIEW_MIN);
        let range_h = CAMERA_VIEW_MIN..=(max_h as u32).max(CAMERA_VIEW_MIN);
        if self.settings.camera_view_shape == ViewShape::Circle {
            if ui
                .add(Slider::new(&mut self.settings.camera_width, range_w.clone()).text("Diameter (px)"))
                .changed()
            {
                self.settings.camera_height = self.settings.camera_width;
                self.settings.normalize_camera_view();
                self.dirty = true;
                self.sync_camera_preview(false);
            }
        } else {
            let mut changed = ui
                .add(Slider::new(&mut self.settings.camera_width, range_w.clone()).text("Width (px)"))
                .changed();
            changed |= ui
                .add(Slider::new(&mut self.settings.camera_height, range_h).text("Height (px)"))
                .changed();
            if changed {
                self.settings.normalize_camera_view();
                self.dirty = true;
                self.sync_camera_preview(false);
            }
        }
        if ui
            .add(
                Slider::new(&mut self.settings.camera_zoom, 15..=250)
                    .suffix("%")
                    .text("Zoom"),
            )
            .on_hover_text("Scroll the mouse wheel over the floating viewer to zoom in or out")
            .changed()
        {
            self.settings.camera_zoom = self.settings.camera_zoom.clamp(15, 250);
            if let Some(cam) = self.camera_preview.as_ref() {
                cam.set_zoom(self.settings.camera_zoom);
            }
            self.clamp_camera_view_to_zoom();
            self.dirty = true;
            self.sync_camera_preview(false);
        }
        ui.label(
            RichText::new("Drag the outer edge of the floating viewer to resize it; the picture keeps its scale and the surrounding area is cropped.")
                .weak()
                .small(),
        );
        if ui
            .checkbox(&mut self.settings.camera_mirror_horizontal, "Mirror horizontally")
            .changed()
        {
            self.dirty = true;
            self.sync_camera_preview(false);
        }
        if ui
            .checkbox(&mut self.settings.camera_mirror_vertical, "Mirror vertically")
            .changed()
        {
            self.dirty = true;
            self.sync_camera_preview(false);
        }

        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new("Background removal").strong());
        if ui
            .checkbox(&mut self.settings.camera_remove_background, "Remove Background")
            .changed()
        {
            self.dirty = true;
            let _ = self.settings.save();
            self.sync_camera_preview(false);
        }
        let cam_running = self.camera_preview.is_some();
        let status = match self.camera_preview.as_ref() {
            Some(cam) => cam.background_status(),
            None => camera::BackgroundStatus {
                captured: crate::bg_key::load_reference_from(&crate::bg_key::reference_path())
                    .map(|(w, h, _)| (w, h)),
                capturing: false,
                countdown: None,
            },
        };
        let busy = status.busy();
        ui.horizontal(|ui| {
            if busy {
                if ui
                    .add_enabled(cam_running, egui::Button::new("Cancel Capture"))
                    .on_hover_text("Stop the countdown without changing the saved background")
                    .clicked()
                {
                    if let Some(cam) = self.camera_preview.as_ref() {
                        cam.cancel_background_capture();
                    }
                }
            } else if ui
                .add_enabled(cam_running, egui::Button::new("Capture Background"))
                .on_hover_text("Starts a countdown so you can step out of view before the background is captured")
                .clicked()
            {
                if let Some(cam) = self.camera_preview.as_ref() {
                    cam.request_background_capture();
                }
            }
            if ui
                .add_enabled(cam_running && !busy, egui::Button::new("Clear"))
                .clicked()
            {
                if let Some(cam) = self.camera_preview.as_ref() {
                    cam.clear_background();
                } else {
                    crate::bg_key::clear_reference_at(&crate::bg_key::reference_path());
                }
            }
        });
        let status_color = if status.countdown.is_some() { Color32::from_rgb(0xF5, 0xC2, 0x42) } else if status.captured.is_some() && !status.capturing { GREEN } else { ui.visuals().weak_text_color() };
        ui.label(RichText::new(status.text()).color(status_color).strong());
        if self.settings.camera_remove_background && status.captured.is_none() && cam_running {
            ui.label(
                RichText::new("Remove Background is on — capture a background to start removing it.")
                    .weak()
                    .small(),
            );
        }

        if ui
            .add(Slider::new(&mut self.settings.camera_bg_tolerance, 5..=100).text("Tolerance"))
            .on_hover_text("Higher values remove more of the background, including shadows and lighting changes")
            .changed()
        {
            self.dirty = true;
            self.sync_camera_preview(false);
        }
        if ui
            .add(Slider::new(&mut self.settings.camera_bg_edge_smoothing, 0..=100).text("Edge Smoothing"))
            .on_hover_text("Softens edges and steadies them from frame to frame")
            .changed()
        {
            self.dirty = true;
            self.sync_camera_preview(false);
        }
        if ui
            .add(Slider::new(&mut self.settings.camera_bg_capture_delay_secs, 0..=15).text("Capture delay (seconds)"))
            .on_hover_text("Seconds to step out of view after clicking Capture Background; 0 captures immediately")
            .changed()
        {
            self.dirty = true;
            let _ = self.settings.save();
            self.sync_camera_preview(false);
        }
        if ui
            .checkbox(&mut self.settings.camera_bg_show_border_when_keyed, "Show border when background is removed")
            .on_hover_text("Off: the blue border appears only while the mouse is over the floating camera")
            .changed()
        {
            self.dirty = true;
            let _ = self.settings.save();
            self.sync_camera_preview(false);
        }
        ui.label(
            RichText::new("Tip: turn on Remove Background, step out of view, click Capture Background, then step back in. Only you stay visible; the desktop shows through behind you.")
                .weak()
                .small(),
        );
    }

    fn snapshot_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Snapshot");
        ui.separator();

        ui.label("Capture target");
        ui.horizontal(|ui| {
            for mode in [CaptureMode::Fullscreen, CaptureMode::Window, CaptureMode::Area] {
                if ui
                    .radio_value(&mut self.settings.snapshot_capture_mode, mode, mode.as_str())
                    .changed()
                {
                    self.dirty = true;
                }
            }
        });

        let prev_fmt = self.settings.snapshot_format;
        ComboBox::from_label("Image format")
            .selected_text(self.settings.snapshot_format.as_str())
            .show_ui(ui, |ui| {
                for f in SnapshotFormat::all() {
                    ui.selectable_value(&mut self.settings.snapshot_format, f, f.as_str());
                }
            });
        if self.settings.snapshot_format != prev_fmt {
            self.dirty = true;
        }

        if ui.add(Slider::new(&mut self.settings.snapshot_wait_seconds, 0..=10).text("Delay before snapshot (s)")).changed() {
            self.dirty = true;
        }
        if ui.checkbox(&mut self.settings.snapshot_copy_clipboard, "Copy snapshot to clipboard").changed() {
            self.dirty = true;
        }

        ui.separator();
        ui.label("Snapshot folder");
        ui.horizontal(|ui| {
            ui.label(self.settings.snapshot_folder.display().to_string());
            if ui.button("Browse...").clicked() {
                self.browse_folder(FolderKind::Snapshot);
            }
            if ui.button("Open Folder").clicked() {
                let f = self.settings.snapshot_folder.clone();
                self.open_folder(&f);
            }
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add(egui::Button::new(RichText::new("Take Snapshot").strong()).min_size(egui::vec2(120.0, 30.0))).clicked() {
                self.take_snapshot(self.settings.snapshot_capture_mode);
            }
            if ui
                .add_enabled(
                    self.last_snapshot.is_some(),
                    egui::Button::new("Open Last Snapshot").min_size(egui::vec2(130.0, 30.0)),
                )
                .clicked()
            {
                if let Some(p) = self.last_snapshot.clone() {
                    self.open_file(&p);
                }
            }
        });
    }

    fn timers_tools_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Timers, Visual Aids & Global Hotkeys");
        ui.separator();

        // Timers
        ui.label(RichText::new("Recording Timers").strong());
        if ui.checkbox(&mut self.settings.stop_recording_after, "Auto-stop after duration").changed() {
            self.dirty = true;
        }
        ui.horizontal(|ui| {
            ui.label("H");
            if ui.add(egui::DragValue::new(&mut self.settings.stop_after_hours).range(0..=24)).changed() { self.dirty = true; }
            ui.label("M");
            if ui.add(egui::DragValue::new(&mut self.settings.stop_after_minutes).range(0..=59)).changed() { self.dirty = true; }
            ui.label("S");
            if ui.add(egui::DragValue::new(&mut self.settings.stop_after_seconds).range(0..=59)).changed() { self.dirty = true; }
        });
        if ui.checkbox(&mut self.settings.start_at_enabled, "Scheduled start time (24h local)").changed() {
            self.dirty = true;
        }
        ui.horizontal(|ui| {
            ui.label("Hour");
            if ui.add(egui::DragValue::new(&mut self.settings.start_at_hour).range(0..=23)).changed() { self.dirty = true; }
            ui.label("Minute");
            if ui.add(egui::DragValue::new(&mut self.settings.start_at_minute).range(0..=59)).changed() { self.dirty = true; }
        });
        if ui.checkbox(&mut self.settings.minimized_when_recording_starts, "Minimize window when recording starts").changed() {
            self.dirty = true;
        }

        ui.separator();
        // Showclick & Halo
        ui.label(RichText::new("Showclick & Cursor Halo (drawn into recorded video)").strong());
        if ui.checkbox(&mut self.settings.showclick_on, "Showclick (expanding ring on left/right mouse clicks)").changed() {
            self.dirty = true;
        }
        if self.settings.showclick_on {
            if ui.add(Slider::new(&mut self.settings.showclick_circle_size, 16..=160).text("Click ring size")).changed() { self.dirty = true; }
            if ui.add(Slider::new(&mut self.settings.showclick_circle_opacity, 10..=100).text("Click ring opacity (%)")).changed() { self.dirty = true; }
            if ui.add(Slider::new(&mut self.settings.showclick_circle_showtime, 1..=5).text("Fade duration (s)")).changed() { self.dirty = true; }
        }
        if ui.checkbox(&mut self.settings.showclick_halo, "Cursor Halo (translucent highlight around cursor)").changed() {
            self.dirty = true;
        }
        if self.settings.showclick_halo {
            if ui.add(Slider::new(&mut self.settings.halo_diameter, 16..=160).text("Halo diameter")).changed() { self.dirty = true; }
            if ui.add(Slider::new(&mut self.settings.halo_opacity, 10..=100).text("Halo opacity (%)")).changed() { self.dirty = true; }
        }

        ui.separator();
        // Magnifier
        ui.label(RichText::new("Live Floating Magnifier Loupe").strong());
        let mut mag_changed = false;
        mag_changed |= ui.checkbox(&mut self.settings.magnifier_on, "Enable Magnifier (follows cursor in real time)").changed();
        let prev_mshape = self.settings.magnifier_shape;
        ComboBox::from_label("Magnifier shape")
            .selected_text(self.settings.magnifier_shape.as_str())
            .show_ui(ui, |ui| {
                for s in [MagnifierShape::Circle, MagnifierShape::Ellipse, MagnifierShape::Rectangle] {
                    ui.selectable_value(&mut self.settings.magnifier_shape, s, s.as_str());
                }
            });
        if self.settings.magnifier_shape != prev_mshape {
            mag_changed = true;
        }
        mag_changed |= ui.add(Slider::new(&mut self.settings.magnifier_zoom, 2..=4).text("Zoom (x)")).changed();
        mag_changed |= ui.add(Slider::new(&mut self.settings.magnifier_size, 120..=420).text("Loupe size (px)")).changed();
        if mag_changed {
            self.magnifier.update(
                self.settings.magnifier_on,
                self.settings.magnifier_size,
                self.settings.magnifier_zoom,
                self.settings.magnifier_shape,
            );
            self.dirty = true;
        }

        ui.separator();
        // Global Hotkeys
        ui.label(RichText::new("Global Hotkeys (work even when minimized or in another app)").strong());
        let hk_status = if self.global_hotkeys.registered {
            RichText::new("Active").color(GREEN).strong()
        } else {
            RichText::new("Unavailable (in use by another app)").color(AMBER)
        };
        ui.horizontal(|ui| {
            ui.label("Status:");
            ui.label(hk_status);
        });
        ui.label("• Ctrl + Shift + F10  —  Start / Stop recording");
        ui.label("• Ctrl + Shift + F11  —  Pause / Continue recording");
        ui.label("• Ctrl + Shift + F12  —  Take Snapshot");
    }

    fn recordings_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Recordings Library");
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("Open Video Folder").clicked() {
                let f = self.settings.video_folder.clone();
                self.open_folder(&f);
            }
            if ui.button("Open Any File...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .set_directory(&self.settings.video_folder)
                    .add_filter("Video", &["mp4", "mkv", "webm", "mov", "avi", "gif"])
                    .pick_file()
                {
                    self.open_file(&p);
                }
            }
        });
        ui.separator();

        let entries = self.list_recordings();
        if entries.is_empty() {
            ui.label("No recordings found in the video folder yet.");
            return;
        }

        egui::Grid::new("recordings_grid")
            .striped(true)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Filename").strong());
                ui.label(RichText::new("Size").strong());
                ui.label(RichText::new("Modified").strong());
                ui.label(RichText::new("Actions").strong());
                ui.end_row();

                for entry in entries {
                    ui.label(&entry.name);
                    ui.label(format_size(entry.size_bytes));
                    ui.label(format_age(entry.modified_secs));
                    ui.horizontal(|ui| {
                        if ui.button("Play").clicked() {
                            self.open_file(&entry.path);
                        }
                        if ui.button("Show in Explorer").clicked() {
                            self.reveal_in_explorer(&entry.path);
                        }
                        if self.confirm_delete.as_ref() == Some(&entry.path) {
                            if ui.button(RichText::new("Confirm Delete").color(RED).strong()).clicked() {
                                if let Err(e) = std::fs::remove_file(&entry.path) {
                                    self.log_line(format!("Delete failed: {e}"));
                                } else {
                                    self.log_line(format!("Deleted: {}", entry.name));
                                }
                                self.confirm_delete = None;
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirm_delete = None;
                            }
                        } else if ui.button("Delete").clicked() {
                            self.confirm_delete = Some(entry.path.clone());
                        }
                    });
                    ui.end_row();
                }
            });
    }

    fn log_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("Log & Diagnostics");
        ui.separator();

        ui.label(RichText::new("Detected Hardware & Environment").strong());
        ui.label(format!(
            "FFmpeg: {}",
            self.ffmpeg_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Not found".to_string())
        ));
        ui.label(format!(
            "Verified Encoders: {}",
            if self.ffmpeg_encoders.is_empty() {
                "None".to_string()
            } else {
                self.ffmpeg_encoders.join(", ")
            }
        ));
        ui.label(format!("Active encoder: {}", self.encoder_label));
        ui.label(format!("Capture backend: {}", capture::active_backend_label()));
        ui.label(format!("Monitors ({}):", self.monitors.len()));
        for m in &self.monitors {
            ui.label(format!("  • {}", monitor_label(m)));
        }
        ui.label(format!(
            "Microphones ({}): {}",
            self.audio_devices.len(),
            if self.audio_devices.is_empty() { "None".to_string() } else { self.audio_devices.join(", ") }
        ));
        ui.label(format!(
            "Webcams ({}): {}",
            self.cameras.len(),
            if self.cameras.is_empty() { "None".to_string() } else { self.cameras.join(", ") }
        ));

        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("Refresh Hardware").clicked() {
                self.refresh_monitors();
                self.refresh_windows();
                self.refresh_devices();
                self.refresh_encoder_label();
                let probed = capture::probe_capture_backend(
                    self.settings.capture_mode == crate::settings::CaptureMode::Window,
                );
                self.log_line(format!(
                    "Hardware diagnostics refreshed. Capture backend: {}",
                    probed.display_label()
                ));
            }
            if ui.button("Clear Log").clicked() {
                self.log.clear();
                self.status_note.clear();
            }
        });
        ui.separator();
        for line in &self.log {
            ui.label(line);
        }
    }
}
