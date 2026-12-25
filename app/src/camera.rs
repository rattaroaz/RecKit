//! DirectShow webcam enumeration and live floating topmost Camera Preview Window
//! (QvkCameraWindow equivalent).
//!
//! Streams raw bgr24 frames at the user-selected `camera_resolution` from the
//! selected DirectShow webcam via ffmpeg into a draggable, resizable, topmost
//! Win32 popup window. Because the floating window sits directly on the desktop
//! where the user placed it, screen capture records it automatically with zero
//! DirectShow device conflict.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::time::Instant;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::bg_key;
use crate::settings::{CameraCorner, ViewShape};

static CAM_SRC_W: AtomicU32 = AtomicU32::new(640);
static CAM_SRC_H: AtomicU32 = AtomicU32::new(480);

pub const CAMERA_RESOLUTIONS: &[&str] = &["320x240", "640x480", "1280x720", "1920x1080"];

/// Parse a `WIDTHxHEIGHT` camera resolution string.
pub fn parse_camera_resolution(s: &str) -> Option<(u32, u32)> {
    let trimmed = s.trim().to_ascii_lowercase();
    let (w, h) = trimmed.split_once('x')?;
    let width = w.trim().parse::<u32>().ok()?;
    let height = h.trim().parse::<u32>().ok()?;
    if width >= 16 && height >= 16 && width <= 7680 && height <= 4320 {
        Some((width, height))
    } else {
        None
    }
}

pub fn camera_src_size() -> (u32, u32) {
    (CAM_SRC_W.load(Ordering::SeqCst), CAM_SRC_H.load(Ordering::SeqCst))
}

fn set_camera_src_size(w: u32, h: u32) {
    CAM_SRC_W.store(w.max(16), Ordering::SeqCst);
    CAM_SRC_H.store(h.max(16), Ordering::SeqCst);
}

/// Choose an exact format if the device offers it, otherwise the nearest by pixel area.
pub fn nearest_camera_format(requested: (u32, u32), offered: &[(u32, u32)]) -> (u32, u32) {
    if offered.is_empty() {
        return requested;
    }
    if offered.iter().any(|&f| f == requested) {
        return requested;
    }
    let req_area = requested.0 as i64 * requested.1 as i64;
    offered
        .iter()
        .copied()
        .min_by_key(|&(w, h)| {
            let area = w as i64 * h as i64;
            let aspect_req = requested.0 as f32 / requested.1.max(1) as f32;
            let aspect = w as f32 / h.max(1) as f32;
            let aspect_pen = ((aspect - aspect_req).abs() * 1000.0) as i64;
            (area - req_area).abs() + aspect_pen
        })
        .unwrap_or(requested)
}

/// Parse `s=WIDTHxHEIGHT` entries from ffmpeg dshow `-list_options` output.
pub fn parse_dshow_camera_formats(stderr: &str) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for line in stderr.lines() {
        let lower = line.to_ascii_lowercase();
        let mut rest = lower.as_str();
        while let Some(idx) = rest.find("s=") {
            rest = &rest[idx + 2..];
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == 'x')
                .collect();
            if let Some(fmt) = parse_camera_resolution(&token) {
                if !out.contains(&fmt) {
                    out.push(fmt);
                }
            }
        }
    }
    out
}

pub fn list_camera_formats(ffmpeg_path: &Path, device: &str) -> Vec<(u32, u32)> {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-list_options",
        "true",
        "-f",
        "dshow",
        "-i",
        &format!("video={}", device),
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    parse_dshow_camera_formats(&String::from_utf8_lossy(&out.stderr))
}

pub const CAMERA_ZOOM_MIN: u32 = 15;
pub const CAMERA_ZOOM_MAX: u32 = 250;
pub const CAMERA_ZOOM_DEFAULT: u32 = 60;
pub const CAMERA_ZOOM_STEP: i32 = 5;

pub const VIEW_MIN: i32 = 64;
pub const VIEW_MAX: i32 = 1600;
/// Width of the outer rim band that resizes the floating viewer when dragged.
const RESIZE_RIM: i32 = 12;

/// Enumerate DirectShow video devices via ffmpeg.
pub fn enumerate_video_devices(ffmpeg_path: &Path) -> Vec<String> {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(["-list_devices", "true", "-f", "dshow", "-i", "dummy"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stderr);
    parse_dshow_video_devices(&text)
}

pub fn parse_dshow_video_devices(stderr: &str) -> Vec<String> {
    let mut devices = Vec::new();
    let mut in_video_section = false;
    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.contains("DirectShow video devices") {
            in_video_section = true;
            continue;
        }
        if trimmed.contains("DirectShow audio devices") {
            in_video_section = false;
            continue;
        }
        if trimmed.contains("Alternative name") {
            continue;
        }
        let is_video_line = trimmed.ends_with("(video)") || in_video_section;
        if is_video_line && !trimmed.ends_with("(audio)") {
            if let Some(start) = trimmed.find('"') {
                if let Some(end) = trimmed[start + 1..].find('"') {
                    let name = trimmed[start + 1..start + 1 + end].to_string();
                    if !name.is_empty() && !devices.contains(&name) {
                        devices.push(name);
                    }
                }
            }
        }
    }
    devices
}

#[derive(Clone, Debug)]
struct FrameBuffer {
    width: u32,
    height: u32,
    bgr: Vec<u8>,
    frame_seq: u64,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct PreviewConfig {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    shape: ViewShape,
    mirror_h: bool,
    mirror_v: bool,
    pos_version: u64,
    style_version: u64,
    /// Size (w, h) as last changed by dragging the viewer rim; picked up by the UI.
    user_size: Option<(i32, i32)>,
    /// Zoom in percent (CAMERA_ZOOM_MIN..=CAMERA_ZOOM_MAX).
    zoom: u32,
    /// Zoom as last changed by the mouse wheel over the viewer; picked up by the UI.
    user_zoom: Option<u32>,
}

/// Live floating topmost Camera Preview Window handle.
pub struct CameraPreviewHandle {
    device: String,
    resolution: String,
    cfg: Arc<Mutex<PreviewConfig>>,
    stop: Arc<AtomicBool>,
    child_holder: Arc<Mutex<Option<Child>>>,
    reader_join: Option<thread::JoinHandle<()>>,
    wnd_join: Option<thread::JoinHandle<()>>,
    key: Arc<KeyState>,
}

impl CameraPreviewHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        ffmpeg_path: PathBuf,
        device: String,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        shape: ViewShape,
        mirror_h: bool,
        mirror_v: bool,
        remove_background: bool,
        tolerance: u32,
        smoothing: u32,
        resolution: &str,
    ) -> Result<Self, String> {
        let w = w.clamp(VIEW_MIN, VIEW_MAX);
        let h = h.clamp(VIEW_MIN, VIEW_MAX);
        let requested = parse_camera_resolution(resolution).unwrap_or((640, 480));
        set_camera_src_size(requested.0, requested.1);
        let (src_w, src_h) = camera_src_size();

        let frame_buf = Arc::new(Mutex::new(FrameBuffer {
            width: src_w,
            height: src_h,
            bgr: Vec::new(),
            frame_seq: 0,
            error: None,
        }));

        let cfg = Arc::new(Mutex::new(PreviewConfig {
            x,
            y,
            w,
            h,
            shape,
            mirror_h,
            mirror_v,
            pos_version: 1,
            style_version: 1,
            user_size: None,
            zoom: CAM_ZOOM.load(Ordering::SeqCst),
            user_zoom: None,
        }));

        let stop = Arc::new(AtomicBool::new(false));
        let key = Arc::new(KeyState::new(remove_background, tolerance, smoothing, src_w, src_h));
        let child_holder: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

        // Spawn background ffmpeg dshow reader thread
        let dev_clone = device.clone();
        let fb_clone = frame_buf.clone();
        let stop_r = stop.clone();
        let ch_clone = child_holder.clone();
        let key_r = key.clone();
        let reader_join = thread::spawn(move || {
            run_camera_ffmpeg_reader(ffmpeg_path, dev_clone, fb_clone, stop_r, ch_clone, key_r);
        });

        // Spawn topmost Win32 preview window thread
        let fb_w = frame_buf.clone();
        let cfg_w = cfg.clone();
        let stop_w = stop.clone();
        let key_w = key.clone();
        let wnd_join = thread::spawn(move || {
            #[cfg(windows)]
            run_camera_preview_window(fb_w, cfg_w, stop_w, key_w);
            #[cfg(not(windows))]
            {
                let _ = (fb_w, cfg_w, stop_w, key_w);
            }
        });

        Ok(Self {
            device,
            resolution: if parse_camera_resolution(resolution).is_some() {
                resolution.to_string()
            } else {
                format!("{}x{}", src_w, src_h)
            },
            cfg,
            stop,
            child_holder,
            reader_join: Some(reader_join),
            wnd_join: Some(wnd_join),
            key,
        })
    }

    /// Set the zoom (percent of raw camera pixels) from the Camera tab.
    pub fn set_zoom(&self, zoom: u32) {
        let zoom = zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX);
        if let Ok(mut c) = self.cfg.lock() {
            if c.zoom != zoom {
                c.zoom = zoom;
                CAM_ZOOM.store(zoom, Ordering::SeqCst);
            }
        }
    }

    /// Take the zoom the user set with the mouse wheel since the last call.
    pub fn take_user_zoom(&self) -> Option<u32> {
        let mut c = self.cfg.lock().ok()?;
        let z = c.user_zoom.take()?;
        c.zoom = z;
        Some(z)
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    pub fn resolution(&self) -> &str {
        &self.resolution
    }

    /// Update shape, mirror flags, and optionally size.
    pub fn update_style(&self, w: i32, h: i32, shape: ViewShape, mirror_h: bool, mirror_v: bool) {
        if let Ok(mut c) = self.cfg.lock() {
            let (src_w, src_h) = camera_src_size();
            let (w, h) = clamp_viewer_size(shape, w, h, c.zoom, src_w, src_h);
            let size_changed = c.w != w || c.h != h;
            let style_changed =
                size_changed || c.shape != shape || c.mirror_h != mirror_h || c.mirror_v != mirror_v;
            if style_changed {
                c.w = w;
                c.h = h;
                c.shape = shape;
                c.mirror_h = mirror_h;
                c.mirror_v = mirror_v;
                c.style_version += 1;
                let _ = size_changed;
            }
        }
    }

    /// Take the size the user set by dragging the viewer rim since the last call.
    /// The dragged size becomes the configured size without moving or resizing the window.
    pub fn take_user_size(&self) -> Option<(i32, i32)> {
        let mut c = self.cfg.lock().ok()?;
        let size = c.user_size.take()?;
        c.w = size.0;
        c.h = size.1;
        Some(size)
    }

    /// Move the floating camera window to a specific screen position (e.g., corner snap).
    pub fn move_to(&self, x: i32, y: i32, w: i32, h: i32) {
        let w = w.clamp(VIEW_MIN, VIEW_MAX);
        let h = h.clamp(VIEW_MIN, VIEW_MAX);
        if let Ok(mut c) = self.cfg.lock() {
            c.x = x;
            c.y = y;
            c.w = w;
            c.h = h;
            c.pos_version += 1;
        }
    }


    pub fn set_key_options(&self, remove_background: bool, tolerance: u32, smoothing: u32) {
        let k = &self.key;
        let changed = k.remove_background.swap(remove_background, Ordering::SeqCst) != remove_background
            || k.tolerance.swap(tolerance, Ordering::SeqCst) != tolerance
            || k.smoothing.swap(smoothing, Ordering::SeqCst) != smoothing;
        if changed {
            k.bump();
        }
    }

    pub fn request_background_capture(&self) {
        self.key.cancel_requested.store(false, Ordering::SeqCst);
        self.key.start_requested.store(true, Ordering::SeqCst);
        self.key.bump();
    }

    pub fn cancel_background_capture(&self) {
        self.key.start_requested.store(false, Ordering::SeqCst);
        self.key.cancel_requested.store(true, Ordering::SeqCst);
        self.key.bump();
    }

    pub fn set_capture_options(&self, delay_secs: u32, show_border_when_keyed: bool) {
        let k = &self.key;
        let changed = k.capture_delay_secs.swap(delay_secs.min(bg_key::CAPTURE_DELAY_MAX), Ordering::SeqCst)
            != delay_secs.min(bg_key::CAPTURE_DELAY_MAX)
            || k.show_border_when_keyed.swap(show_border_when_keyed, Ordering::SeqCst) != show_border_when_keyed;
        if changed {
            k.bump();
        }
    }

    pub fn clear_background(&self) {
        self.key.start_requested.store(false, Ordering::SeqCst);
        self.key.cancel_requested.store(true, Ordering::SeqCst);
        self.key.clear_requested.store(true, Ordering::SeqCst);
    }

    pub fn background_status(&self) -> BackgroundStatus {
        let phase = self.key.phase.load(Ordering::SeqCst);
        let pending = self.key.start_requested.load(Ordering::SeqCst);
        BackgroundStatus {
            captured: self.key.reference_dims.lock().ok().and_then(|d| *d),
            capturing: phase == 2 || (pending && self.key.capture_delay_secs.load(Ordering::SeqCst) == 0),
            countdown: if phase == 1 {
                Some(self.key.countdown_remaining.load(Ordering::SeqCst))
            } else if pending && phase == 0 {
                Some(self.key.capture_delay_secs.load(Ordering::SeqCst)).filter(|&d| d > 0)
            } else {
                None
            },
        }
    }

    /// Stop the preview window and immediately kill the ffmpeg child process.
    pub fn stop(mut self) {
        self.shutdown_internal();
    }

    fn shutdown_internal(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.child_holder.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(j) = self.wnd_join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.reader_join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for CameraPreviewHandle {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

/// Compute initial screen position (x, y) for a camera window snapped to a monitor corner.
pub fn corner_position(
    mon_x: i32,
    mon_y: i32,
    mon_w: i32,
    mon_h: i32,
    cam_w: i32,
    cam_h: i32,
    corner: CameraCorner,
) -> (i32, i32) {
    let margin = 24;
    match corner {
        CameraCorner::TopLeft => (mon_x + margin, mon_y + margin),
        CameraCorner::TopRight => (mon_x + mon_w - cam_w - margin, mon_y + margin),
        CameraCorner::BottomLeft => (mon_x + margin, mon_y + mon_h - cam_h - margin - 44),
        CameraCorner::BottomRight => (
            mon_x + mon_w - cam_w - margin,
            mon_y + mon_h - cam_h - margin - 44,
        ),
    }
}

/// Shared background-removal controls between the UI, the ffmpeg reader and the preview window.
#[derive(Debug)]
pub struct KeyState {
    pub remove_background: AtomicBool,
    pub tolerance: AtomicU32,
    pub smoothing: AtomicU32,
    clear_requested: AtomicBool,
    reference: Mutex<Option<bg_key::SharedModel>>,
    reference_dims: Mutex<Option<(u32, u32)>>,
    status: Mutex<String>,
    revision: AtomicU64,
    capture_delay_secs: AtomicU32,
    show_border_when_keyed: AtomicBool,
    start_requested: AtomicBool,
    cancel_requested: AtomicBool,
    /// 0 idle, 1 countdown, 2 sampling
    phase: AtomicU8,
    countdown_remaining: AtomicU32,
}

impl KeyState {
    fn new(remove_background: bool, tolerance: u32, smoothing: u32, src_w: u32, src_h: u32) -> Self {
        let loaded = bg_key::load_model_from(&bg_key::reference_path())
            .filter(|m| m.width == src_w && m.height == src_h);
        let dims = loaded.as_ref().map(|m| (m.width, m.height));
        Self {
            remove_background: AtomicBool::new(remove_background),
            tolerance: AtomicU32::new(tolerance),
            smoothing: AtomicU32::new(smoothing),
            clear_requested: AtomicBool::new(false),
            reference: Mutex::new(loaded.map(Arc::new)),
            reference_dims: Mutex::new(dims),
            status: Mutex::new(bg_key::status_text(dims)),
            revision: AtomicU64::new(1),
            capture_delay_secs: AtomicU32::new(bg_key::CAPTURE_DELAY_DEFAULT),
            show_border_when_keyed: AtomicBool::new(false),
            start_requested: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            phase: AtomicU8::new(0),
            countdown_remaining: AtomicU32::new(0),
        }
    }

    fn bump(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    fn set_status(&self, text: String) {
        if let Ok(mut s) = self.status.lock() {
            *s = text;
        }
        self.bump();
    }

    fn reference(&self) -> Option<bg_key::SharedModel> {
        self.reference.lock().ok().and_then(|r| r.clone())
    }
}

/// UI-side view of the background removal state (works while the camera is off too).
#[derive(Clone, Debug)]
pub struct BackgroundStatus {
    pub captured: Option<(u32, u32)>,
    pub capturing: bool,
    pub countdown: Option<u32>,
}

impl BackgroundStatus {
    pub fn busy(&self) -> bool {
        self.capturing || self.countdown.is_some()
    }

    pub fn text(&self) -> String {
        if let Some(secs) = self.countdown {
            bg_key::countdown_text(secs)
        } else if self.capturing {
            "Capturing background...".to_string()
        } else {
            bg_key::status_text(self.captured)
        }
    }
}

fn run_camera_ffmpeg_reader(
    ffmpeg_path: PathBuf,
    device: String,
    frame_buf: Arc<Mutex<FrameBuffer>>,
    stop: Arc<AtomicBool>,
    child_holder: Arc<Mutex<Option<Child>>>,
    key: Arc<KeyState>,
) {
    let offered = list_camera_formats(&ffmpeg_path, &device);
    if !offered.is_empty() {
        let chosen = nearest_camera_format(camera_src_size(), &offered);
        set_camera_src_size(chosen.0, chosen.1);
        if let Ok(mut fb) = frame_buf.lock() {
            fb.width = chosen.0;
            fb.height = chosen.1;
        }
        if let Some(model) = bg_key::load_model_from(&bg_key::reference_path()) {
            if model.width != chosen.0 || model.height != chosen.1 {
                if let Ok(mut r) = key.reference.lock() {
                    *r = None;
                }
                if let Ok(mut d) = key.reference_dims.lock() {
                    *d = None;
                }
            }
        }
    }
    let (src_w, src_h) = camera_src_size();
    let mut cmd = Command::new(&ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "dshow",
        "-video_size",
        &format!("{}x{}", src_w, src_h),
        "-i",
        &format!("video={}", device),
        "-vf",
        &format!("scale={}:{}", src_w, src_h),
        "-f",
        "rawvideo",
        "-pix_fmt",
        "bgr24",
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Ok(mut fb) = frame_buf.lock() {
                fb.error = Some(format!("Camera spawn error: {}", e));
            }
            return;
        }
    };

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        if let Ok(mut fb) = frame_buf.lock() {
            fb.error = Some("Camera stdout unavailable".to_string());
        }
        return;
    };

    if let Ok(mut guard) = child_holder.lock() {
        *guard = Some(child);
    }

    let (src_w, src_h) = camera_src_size();
    let frame_bytes = (src_w as usize) * (src_h as usize) * 3;
    let mut raw = vec![0u8; frame_bytes];
    let mut burst: Vec<Vec<u8>> = Vec::new();
    let mut countdown = bg_key::CaptureCountdown::new();
    let clock = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        match stdout.read_exact(&mut raw) {
            Ok(()) => {
                let now_ms = clock.elapsed().as_millis() as u64;
                let idle_status = |key: &KeyState| {
                    let dims = key.reference_dims.lock().ok().and_then(|d| *d);
                    bg_key::status_text(dims)
                };
                if key.clear_requested.swap(false, Ordering::SeqCst) {
                    burst.clear();
                    countdown.cancel();
                    key.phase.store(0, Ordering::SeqCst);
                    if let Ok(mut r) = key.reference.lock() {
                        *r = None;
                    }
                    if let Ok(mut d) = key.reference_dims.lock() {
                        *d = None;
                    }
                    bg_key::clear_reference_at(&bg_key::reference_path());
                    key.set_status(bg_key::status_text(None));
                }
                if key.cancel_requested.swap(false, Ordering::SeqCst) {
                    if countdown.phase() != bg_key::CapturePhase::Idle {
                        burst.clear();
                        countdown.cancel();
                        key.phase.store(0, Ordering::SeqCst);
                        key.set_status(idle_status(&key));
                    }
                }
                if key.start_requested.swap(false, Ordering::SeqCst) {
                    burst.clear();
                    let delay = key.capture_delay_secs.load(Ordering::SeqCst);
                    match countdown.start(delay, now_ms) {
                        bg_key::CaptureEvent::BeginSampling => {
                            key.phase.store(2, Ordering::SeqCst);
                            key.set_status("Capturing background...".to_string());
                        }
                        bg_key::CaptureEvent::None => {
                            key.countdown_remaining.store(delay, Ordering::SeqCst);
                            key.phase.store(1, Ordering::SeqCst);
                            key.set_status(bg_key::countdown_text(delay));
                        }
                    }
                }
                if countdown.tick(now_ms) == bg_key::CaptureEvent::BeginSampling {
                    key.phase.store(2, Ordering::SeqCst);
                    key.set_status("Capturing background...".to_string());
                }
                if let bg_key::CapturePhase::Countdown { remaining_secs } = countdown.phase() {
                    if key.countdown_remaining.swap(remaining_secs, Ordering::SeqCst) != remaining_secs {
                        key.set_status(bg_key::countdown_text(remaining_secs));
                    }
                }
                if countdown.phase() == bg_key::CapturePhase::Sampling {
                    burst.push(raw.clone());
                    if burst.len() >= bg_key::CAPTURE_BURST_FRAMES {
                        countdown.finish_sampling();
                        key.phase.store(0, Ordering::SeqCst);
                        if let Some(model) =
                            bg_key::model_from_frames(&burst, src_w, src_h)
                        {
                            let path = bg_key::reference_path();
                            let _ = bg_key::save_model_to(&path, &model);
                            if let Ok(mut r) = key.reference.lock() {
                                *r = Some(Arc::new(model));
                            }
                            if let Ok(mut d) = key.reference_dims.lock() {
                                *d = Some((src_w, src_h));
                            }
                            key.set_status(bg_key::status_text(Some((src_w, src_h))));
                        }
                        burst.clear();
                    }
                }
                if let Ok(mut fb) = frame_buf.lock() {
                    fb.bgr.clear();
                    fb.bgr.extend_from_slice(&raw);
                    fb.frame_seq = fb.frame_seq.wrapping_add(1);
                    fb.error = None;
                }
            }
            Err(_) => {
                if !stop.load(Ordering::Relaxed) {
                    if let Ok(mut fb) = frame_buf.lock() {
                        fb.error = Some("Camera stream ended (device busy or disconnected)".to_string());
                    }
                }
                break;
            }
        }
    }

    if let Ok(mut guard) = child_holder.lock() {
        if let Some(mut c) = guard.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Center and radii of the ellipse used by Circle (rx == ry) and Oval shapes.
fn shape_radii(shape: ViewShape, w: i32, h: i32) -> (f32, f32, f32, f32) {
    if shape == ViewShape::Circle {
        let d = w.min(h) as f32;
        (w as f32 / 2.0, h as f32 / 2.0, d / 2.0, d / 2.0)
    } else {
        (w as f32 / 2.0, h as f32 / 2.0, w as f32 / 2.0, h as f32 / 2.0)
    }
}

/// Approximate distance in pixels from a point to the shape boundary (positive = inside).
fn shape_edge_distance(shape: ViewShape, x: f32, y: f32, w: i32, h: i32) -> f32 {
    match shape {
        ViewShape::Rectangle => x.min(y).min(w as f32 - x).min(h as f32 - y),
        _ => {
            let (cx, cy, rx, ry) = shape_radii(shape, w, h);
            let nx = (x - cx) / rx.max(1.0);
            let ny = (y - cy) / ry.max(1.0);
            let r = (nx * nx + ny * ny).sqrt();
            (1.0 - r) * rx.min(ry)
        }
    }
}

/// Window pixels per source pixel. Only the zoom setting changes it; the viewer size never does.
pub fn view_scale(zoom_percent: u32) -> f32 {
    zoom_percent.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX) as f32 / 100.0
}

/// Largest viewer size (w, h) that still fits inside the zoomed camera frame, so resizing
/// never runs past the camera image. Circle uses the smaller side as its diameter.
pub fn max_viewer_size(shape: ViewShape, zoom_percent: u32, sw: u32, sh: u32) -> (i32, i32) {
    let z = view_scale(zoom_percent);
    let mw = ((sw as f32 * z).floor() as i32).clamp(VIEW_MIN, VIEW_MAX);
    let mh = ((sh as f32 * z).floor() as i32).clamp(VIEW_MIN, VIEW_MAX);
    if shape == ViewShape::Circle {
        let d = mw.min(mh);
        (d, d)
    } else {
        (mw, mh)
    }
}

/// Clamp a viewer size to [VIEW_MIN, max_viewer_size] for the shape and zoom.
pub fn clamp_viewer_size(shape: ViewShape, w: i32, h: i32, zoom_percent: u32, sw: u32, sh: u32) -> (i32, i32) {
    let (mw, mh) = max_viewer_size(shape, zoom_percent, sw, sh);
    if shape == ViewShape::Circle {
        let d = w.min(h).clamp(VIEW_MIN, mw);
        (d, d)
    } else {
        (w.clamp(VIEW_MIN, mw), h.clamp(VIEW_MIN, mh))
    }
}

/// Source coordinate (continuous, pixel centers at n+0.5) shown at window pixel (x, y).
pub fn source_coord(x: i32, y: i32, w: i32, h: i32, sw: u32, sh: u32, zoom_percent: u32) -> (f32, f32) {
    let scale = view_scale(zoom_percent);
    let sx = sw as f32 / 2.0 + (x as f32 + 0.5 - w as f32 / 2.0) / scale;
    let sy = sh as f32 / 2.0 + (y as f32 + 0.5 - h as f32 / 2.0) / scale;
    (sx, sy)
}

fn nearest_index(v: f32, n: usize) -> usize {
    (v.floor().max(0.0) as usize).min(n.saturating_sub(1))
}

/// eesize zones of the floating viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RimZone {
    Move,
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Which drag action a point inside the viewer performs. The outer rim resizes; for Circle
/// and Oval the rim follows the curved boundary, which stays visible (alpha > 0) and hittable.
pub fn rim_zone(shape: ViewShape, x: i32, y: i32, w: i32, h: i32) -> RimZone {
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    if shape_coverage(shape, x, y, w, h) == 0 {
        return RimZone::Move;
    }
    let rim = RESIZE_RIM as f32;
    if shape == ViewShape::Rectangle {
        let left = px < rim;
        let right = px > w as f32 - rim;
        let top = py < rim;
        let bottom = py > h as f32 - rim;
        return match (left, right, top, bottom) {
            (true, _, true, _) => RimZone::TopLeft,
            (_, true, true, _) => RimZone::TopRight,
            (true, _, _, true) => RimZone::BottomLeft,
            (_, true, _, true) => RimZone::BottomRight,
            (true, _, _, _) => RimZone::Left,
            (_, true, _, _) => RimZone::Right,
            (_, _, true, _) => RimZone::Top,
            (_, _, _, true) => RimZone::Bottom,
            _ => RimZone::Move,
        };
    }
    if shape_edge_distance(shape, px, py, w, h) > rim {
        return RimZone::Move;
    }
    let (cx, cy, rx, ry) = shape_radii(shape, w, h);
    let nx = (px - cx) / rx.max(1.0);
    let ny = (py - cy) / ry.max(1.0);
    let angle = ny.atan2(nx).to_degrees();
    let sector = ((angle + 22.5).rem_euclid(360.0) / 45.0).floor() as i32;
    match sector {
        0 => RimZone::Right,
        1 => RimZone::BottomRight,
        2 => RimZone::Bottom,
        3 => RimZone::BottomLeft,
        4 => RimZone::Left,
        5 => RimZone::TopLeft,
        6 => RimZone::Top,
        _ => RimZone::TopRight,
    }
}

/// New viewer rectangle (x, y, w, h) while dragging the given zone by (dx, dy) from the start rect.
/// The opposite edge/corner stays fixed. Circle keeps width == height, growing or
/// shrinking around its center for side drags.
pub fn resize_from_drag(
    shape: ViewShape,
    zone: RimZone,
    start: (i32, i32, i32, i32),
    dx: i32,
    dy: i32,
    zoom_percent: u32,
) -> (i32, i32, i32, i32) {
    let (x0, y0, w0, h0) = start;
    let (mut left, mut top, mut right, mut bottom) = (false, false, false, false);
    match zone {
        RimZone::Left | RimZone::TopLeft | RimZone::BottomLeft => left = true,
        RimZone::Right | RimZone::TopRight | RimZone::BottomRight => right = true,
        _ => {}
    }
    match zone {
        RimZone::Top | RimZone::TopLeft | RimZone::TopRight => top = true,
        RimZone::Bottom | RimZone::BottomLeft | RimZone::BottomRight => bottom = true,
        _ => {}
    }
    if zone == RimZone::Move {
        return (x0 + dx, y0 + dy, w0, h0);
    }
    let mut w = w0 + if right { dx } else if left { -dx } else { 0 };
    let mut h = h0 + if bottom { dy } else if top { -dy } else { 0 };
    if shape == ViewShape::Circle {
        let horizontal = left || right;
        let vertical = top || bottom;
        let d = if horizontal && vertical {
            if (w - w0).abs() >= (h - h0).abs() { w } else { h }
        } else if horizontal {
            w
        } else {
            h
        };
        let (src_w, src_h) = camera_src_size();
        let (max_d, _) = max_viewer_size(shape, zoom_percent, src_w, src_h);
        let d = d.clamp(VIEW_MIN, max_d);
        let nx = if left {
            x0 + w0 - d
        } else if right {
            x0
        } else {
            x0 + (w0 - d) / 2
        };
        let ny = if top {
            y0 + h0 - d
        } else if bottom {
            y0
        } else {
            y0 + (h0 - d) / 2
        };
        return (nx, ny, d, d);
    }
    let (src_w, src_h) = camera_src_size();
    let (max_w, max_h) = max_viewer_size(shape, zoom_percent, src_w, src_h);
    w = w.clamp(VIEW_MIN, max_w);
    h = h.clamp(VIEW_MIN, max_h);
    let nx = if left { x0 + w0 - w } else { x0 };
    let ny = if top { y0 + h0 - h } else { y0 };
    (nx, ny, w, h)
}

/// Coverage (0..=255) of the chosen view shape at a window pixel, with a 1px anti-aliased edge.
fn shape_coverage(shape: ViewShape, x: i32, y: i32, w: i32, h: i32) -> u8 {
    let (cx, cy, rx, ry) = match shape {
        ViewShape::Rectangle => return 255,
        ViewShape::Ellipse => (w as f32 / 2.0, h as f32 / 2.0, w as f32 / 2.0, h as f32 / 2.0),
        ViewShape::Circle => {
            let d = w.min(h) as f32;
            (w as f32 / 2.0, h as f32 / 2.0, d / 2.0, d / 2.0)
        }
    };
    let px = x as f32 + 0.5;
    let py = y as f32 + 0.5;
    let nx = (px - cx) / rx.max(1.0);
    let ny = (py - cy) / ry.max(1.0);
    let r = (nx * nx + ny * ny).sqrt();
    // Convert normalized radius to approximate pixel distance from the edge.
    let edge_px = (1.0 - r) * rx.min(ry);
    ((edge_px + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Signed pixel distance inside the shape border band (negative = outside shape).
fn border_band(shape: ViewShape, x: i32, y: i32, w: i32, h: i32) -> bool {
    let cov = shape_coverage(shape, x, y, w, h);
    if cov == 0 {
        return false;
    }
    match shape {
        ViewShape::Rectangle => x < 3 || y < 3 || x >= w - 3 || y >= h - 3,
        _ => {
            let inner = shape_coverage(shape, x, y, w, h);
            if inner < 255 {
                return true;
            }
            let (cx, cy, rx, ry) = if shape == ViewShape::Circle {
                let d = w.min(h) as f32;
                (w as f32 / 2.0, h as f32 / 2.0, d / 2.0, d / 2.0)
            } else {
                (w as f32 / 2.0, h as f32 / 2.0, w as f32 / 2.0, h as f32 / 2.0)
            };
            let nx = (x as f32 + 0.5 - cx) / (rx - 3.0).max(1.0);
            let ny = (y as f32 + 0.5 - cy) / (ry - 3.0).max(1.0);
            nx * nx + ny * ny > 1.0
        }
    }
}


/// 5x7 bitmap glyphs for the countdown badge digits.
fn digit_glyph(d: u32) -> [&'static str; 7] {
    match d {
        0 => ["01110", "10001", "10011", "10101", "11001", "10001", "01110"],
        1 => ["00100", "01100", "00100", "00100", "00100", "00100", "01110"],
        2 => ["01110", "10001", "00001", "00010", "00100", "01000", "11111"],
        3 => ["11110", "00001", "00001", "01110", "00001", "00001", "11110"],
        4 => ["00010", "00110", "01010", "10010", "11111", "00010", "00010"],
        5 => ["11111", "10000", "11110", "00001", "00001", "10001", "01110"],
        6 => ["00110", "01000", "10000", "11110", "10001", "10001", "01110"],
        7 => ["11111", "00001", "00010", "00100", "01000", "01000", "01000"],
        8 => ["01110", "10001", "10001", "01110", "10001", "10001", "01110"],
        _ => ["01110", "10001", "10001", "01111", "00001", "00010", "01100"],
    }
}

fn put_canvas_px(canvas: &mut [u8], w: usize, h: usize, x: i32, y: i32, bgra: [u8; 4]) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let i = (y as usize * w + x as usize) * 4;
    canvas[i..i + 4].copy_from_slice(&bgra);
}

/// Large readable badge on the premultiplied BGRA canvas.
/// Some(n) shows the countdown number; None shows three dots while sampling.
fn draw_capture_badge(canvas: &mut [u8], w: usize, h: usize, remaining: Option<u32>) {
    if w < 40 || h < 40 {
        return;
    }
    let digits: Vec<u32> = match remaining {
        Some(n) if n >= 10 => vec![n / 10, n % 10],
        Some(n) => vec![n],
        None => vec![],
    };
    let scale = ((h / 12).max(3)) as i32;
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let gap = scale;
    let pad = 2 * scale;
    let content_w = if digits.is_empty() {
        3 * 3 * scale + 2 * gap
    } else {
        digits.len() as i32 * glyph_w + (digits.len() as i32 - 1) * gap
    };
    let bw = content_w + 2 * pad;
    let bh = glyph_h + 2 * pad;
    let bx = (w as i32 - bw) / 2;
    let by = (h as i32 - bh) / 2;
    let radius = 2 * scale;
    for y in by.max(0)..(by + bh).min(h as i32) {
        for x in bx.max(0)..(bx + bw).min(w as i32) {
            let cx = if x < bx + radius {
                bx + radius
            } else if x >= bx + bw - radius {
                bx + bw - radius - 1
            } else {
                x
            };
            let cy = if y < by + radius {
                by + radius
            } else if y >= by + bh - radius {
                by + bh - radius - 1
            } else {
                y
            };
            let dx = (x - cx) as f32;
            let dy = (y - cy) as f32;
            if dx * dx + dy * dy > (radius * radius) as f32 {
                continue;
            }
            let i = (y as usize * w + x as usize) * 4;
            let a = 224u32;
            for (c, bg) in [18u32, 18, 18].iter().enumerate() {
                let dst = canvas[i + c] as u32;
                canvas[i + c] = ((bg * a + dst * (255 - a)) / 255) as u8;
            }
            let da = canvas[i + 3] as u32;
            canvas[i + 3] = (a + da * (255 - a) / 255) as u8;
        }
    }
    let mut px = bx + pad;
    let py = by + pad;
    if digits.is_empty() {
        let dot = 3 * scale;
        for k in 0..3 {
            let ox = px + k * (dot + gap);
            let oy = py + glyph_h / 2 - dot / 2;
            for y in oy..oy + dot {
                for x in ox..ox + dot {
                    put_canvas_px(canvas, w, h, x, y, [255, 255, 255, 255]);
                }
            }
        }
        return;
    }
    for d in digits {
        let g = digit_glyph(d);
        for (ry, row) in g.iter().enumerate() {
            for (rx, ch) in row.chars().enumerate() {
                if ch == '1' {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            put_canvas_px(
                                canvas,
                                w,
                                h,
                                px + rx as i32 * scale + sx,
                                py + ry as i32 * scale + sy,
                                [255, 255, 255, 255],
                            );
                        }
                    }
                }
            }
        }
        px += glyph_w + gap;
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
struct DragState {
    zone: RimZone,
    cursor: (i32, i32),
    rect: (i32, i32, i32, i32),
    resized: bool,
}

#[cfg(windows)]
static CAM_DRAG: Mutex<Option<DragState>> = Mutex::new(None);
#[cfg(windows)]
static CAM_USER_SIZE: Mutex<Option<(i32, i32)>> = Mutex::new(None);
#[cfg(windows)]
static CAM_SHAPE: AtomicU8 = AtomicU8::new(0);
static CAM_ZOOM: AtomicU32 = AtomicU32::new(CAMERA_ZOOM_DEFAULT);
#[cfg(windows)]
static CAM_USER_ZOOM: Mutex<Option<u32>> = Mutex::new(None);
#[cfg(windows)]
static CAM_ZOOM_DIRTY: AtomicBool = AtomicBool::new(false);

fn shape_code(shape: ViewShape) -> u8 {
    match shape {
        ViewShape::Rectangle => 0,
        ViewShape::Ellipse => 1,
        ViewShape::Circle => 2,
    }
}

fn shape_from_code(code: u8) -> ViewShape {
    match code {
        1 => ViewShape::Ellipse,
        2 => ViewShape::Circle,
        _ => ViewShape::Rectangle,
    }
}

#[cfg(windows)]
fn run_camera_preview_window(
    frame_buf: Arc<Mutex<FrameBuffer>>,
    cfg: Arc<Mutex<PreviewConfig>>,
    stop: Arc<AtomicBool>,
    key: Arc<KeyState>,
) {
    use std::ffi::c_void;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetCursorPos, GetWindowRect, LoadCursorW, PeekMessageW, RegisterClassW,
        SetCursor, SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow,
        CS_HREDRAW, CS_VREDRAW, HTCLIENT, HWND_TOPMOST, IDC_ARROW, IDC_SIZEALL, IDC_SIZENESW,
        IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOZORDER, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_CAPTURECHANGED,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_SETCURSOR, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let local_zone = || -> RimZone {
            let mut cursor = POINT::default();
            let mut rc = RECT::default();
            if GetCursorPos(&mut cursor).is_err() || GetWindowRect(hwnd, &mut rc).is_err() {
                return RimZone::Move;
            }
            rim_zone(
                shape_from_code(CAM_SHAPE.load(Ordering::SeqCst)),
                cursor.x - rc.left,
                cursor.y - rc.top,
                rc.right - rc.left,
                rc.bottom - rc.top,
            )
        };
        match msg {
            WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
            WM_SETCURSOR => {
                let id = match local_zone() {
                    RimZone::Left | RimZone::Right => IDC_SIZEWE,
                    RimZone::Top | RimZone::Bottom => IDC_SIZENS,
                    RimZone::TopLeft | RimZone::BottomRight => IDC_SIZENWSE,
                    RimZone::TopRight | RimZone::BottomLeft => IDC_SIZENESW,
                    RimZone::Move => IDC_SIZEALL,
                };
                if let Ok(cursor) = LoadCursorW(None, id) {
                    SetCursor(Some(cursor));
                    return LRESULT(1);
                }
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let notches = delta / 120;
                if notches != 0 {
                    let cur = CAM_ZOOM.load(Ordering::SeqCst) as i32;
                    let next = (cur + notches * CAMERA_ZOOM_STEP)
                        .clamp(CAMERA_ZOOM_MIN as i32, CAMERA_ZOOM_MAX as i32) as u32;
                    if next != cur as u32 {
                        CAM_ZOOM.store(next, Ordering::SeqCst);
                        if let Ok(mut u) = CAM_USER_ZOOM.lock() {
                            *u = Some(next);
                        }
                        CAM_ZOOM_DIRTY.store(true, Ordering::SeqCst);
                    }
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let mut cursor = POINT::default();
                let mut rc = RECT::default();
                if GetCursorPos(&mut cursor).is_ok() && GetWindowRect(hwnd, &mut rc).is_ok() {
                    if let Ok(mut d) = CAM_DRAG.lock() {
                        *d = Some(DragState {
                            zone: local_zone(),
                            cursor: (cursor.x, cursor.y),
                            rect: (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top),
                            resized: false,
                        });
                    }
                    SetCapture(hwnd);
                }
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                let drag = CAM_DRAG.lock().ok().and_then(|d| *d);
                if let Some(drag) = drag {
                    let mut cursor = POINT::default();
                    if GetCursorPos(&mut cursor).is_ok() {
                        let (nx, ny, nw, nh) = resize_from_drag(
                            shape_from_code(CAM_SHAPE.load(Ordering::SeqCst)),
                            drag.zone,
                            drag.rect,
                            cursor.x - drag.cursor.0,
                            cursor.y - drag.cursor.1,
                            CAM_ZOOM.load(Ordering::SeqCst),
                        );
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            nx,
                            ny,
                            nw,
                            nh,
                            SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                        if drag.zone != RimZone::Move {
                            if let Ok(mut d) = CAM_DRAG.lock() {
                                if let Some(d) = d.as_mut() {
                                    d.resized = true;
                                }
                            }
                        }
                    }
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                let drag = CAM_DRAG.lock().ok().and_then(|mut d| d.take());
                if msg == WM_LBUTTONUP {
                    let _ = ReleaseCapture();
                }
                if let Some(drag) = drag {
                    if drag.resized {
                        let mut rc = RECT::default();
                        if GetWindowRect(hwnd, &mut rc).is_ok() {
                            if let Ok(mut u) = CAM_USER_SIZE.lock() {
                                *u = Some((rc.right - rc.left, rc.bottom - rc.top));
                            }
                        }
                    } else {
                        let mut rc = RECT::default();
                        if GetWindowRect(hwnd, &mut rc).is_ok()
                            && (rc.right - rc.left, rc.bottom - rc.top) != (drag.rect.2, drag.rect.3)
                        {
                            if let Ok(mut u) = CAM_USER_SIZE.lock() {
                                *u = Some((rc.right - rc.left, rc.bottom - rc.top));
                            }
                        }
                    }
                }
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    struct LayerSurface {
        dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        bits: *mut u8,
    }

    impl LayerSurface {
        unsafe fn new(w: i32, h: i32) -> Option<Self> {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            Some(Self { dc, bitmap, old, bits: bits as *mut u8 })
        }

        unsafe fn destroy(&mut self) {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name: PCWSTR = w!("RecKitCameraWindowClass");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let (init_x, init_y, init_w, init_h) = cfg
            .lock()
            .map(|c| (c.x, c.y, c.w, c.h))
            .unwrap_or((1600, 800, 280, 210));

        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            class_name,
            w!("eecKit Camera"),
            WS_POPUP,
            init_x,
            init_y,
            init_w,
            init_h,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let mut surface: Option<LayerSurface> = None;
        let mut keyer = bg_key::BackgroundKeyer::new();
        let mut last_keyed = false;
        let mut last_hovered = false;
        let mut last_pos_ver = 0u64;
        let mut last_style_ver = 0u64;
        let mut last_frame_seq = u64::MAX;
        let mut last_revision = 0u64;
        let mut last_size = (0i32, 0i32);
        let mut canvas: Vec<u8> = Vec::new();

        let mut msg = MSG::default();
        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let Some(c) = cfg.lock().ok().map(|g| g.clone()) else {
                thread::sleep(Duration::from_millis(20));
                continue;
            };
            if c.pos_version != last_pos_ver {
                last_pos_ver = c.pos_version;
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    c.x,
                    c.y,
                    c.w,
                    c.h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            if c.style_version != last_style_ver {
                last_style_ver = c.style_version;
                CAM_SHAPE.store(shape_code(c.shape), Ordering::SeqCst);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    c.w,
                    c.h,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOZORDER,
                );
            }
            if let Ok(mut u) = CAM_USER_ZOOM.lock() {
                if let Some(z) = u.take() {
                    if let Ok(mut g) = cfg.lock() {
                        g.zoom = z;
                        g.user_zoom = Some(z);
                    }
                }
            }
            let zoom_changed = CAM_ZOOM_DIRTY.swap(false, Ordering::SeqCst);
            if let Ok(mut u) = CAM_USER_SIZE.lock() {
                if let Some(size) = u.take() {
                    if let Ok(mut g) = cfg.lock() {
                        g.user_size = Some(size);
                    }
                }
            }

            let mut rc = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rc);
            let mut w = (rc.right - rc.left).max(1);
            let mut h = (rc.bottom - rc.top).max(1);
            let zoom_now = CAM_ZOOM.load(Ordering::SeqCst);
            let shape_now = shape_from_code(CAM_SHAPE.load(Ordering::SeqCst));
            let (src_w, src_h) = camera_src_size();
            let (cw, ch) = clamp_viewer_size(shape_now, w, h, zoom_now, src_w, src_h);
            let dragging = CAM_DRAG.lock().ok().map(|d| d.is_some()).unwrap_or(false);
            if (cw, ch) != (w, h) && !dragging {
                // Zooming out (or a shape change) left the viewer larger than the zoomed
                // camera frame: shrink it around its center instead of zooming or adding bars.
                let nx = rc.left + (w - cw) / 2;
                let ny = rc.top + (h - ch) / 2;
                let _ = SetWindowPos(hwnd, None, nx, ny, cw, ch, SWP_NOACTIVATE | SWP_NOZORDER);
                if let Ok(mut g) = cfg.lock() {
                    g.w = cw;
                    g.h = ch;
                    g.user_size = Some((cw, ch));
                }
                w = cw;
                h = ch;
            }

            // Check the sequence number without copying the frame, so idle polls stay cheap.
            let seq = frame_buf.lock().map(|fb| fb.frame_seq).unwrap_or(0);
            let revision = key.revision.load(Ordering::SeqCst);
            let size_changed = last_size != (w, h);
            let new_frame = seq != last_frame_seq;
            let mut cursor = POINT::default();
            let hovered = GetCursorPos(&mut cursor).is_ok()
                && cursor.x >= rc.left
                && cursor.x < rc.right
                && cursor.y >= rc.top
                && cursor.y < rc.bottom;
            let hover_changed = hovered != last_hovered;
            last_hovered = hovered;
            let _ = zoom_changed;
            if !new_frame && revision == last_revision && !size_changed && !hover_changed && !zoom_changed {
                // Short poll so a newly arrived camera frame is shown within a few ms.
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            let (sw, sh, frame, err) = frame_buf
                .lock()
                .map(|fb| (fb.width, fb.height, fb.bgr.clone(), fb.error.clone()))
                .unwrap_or({
                    let (sw, sh) = camera_src_size();
                    (sw, sh, Vec::new(), None)
                });
            last_frame_seq = seq;
            last_revision = revision;
            last_size = (w, h);

            if size_changed || surface.is_none() {
                if let Some(mut s) = surface.take() {
                    s.destroy();
                }
                surface = LayerSurface::new(w, h);
            }
            let Some(surf) = surface.as_mut() else {
                thread::sleep(Duration::from_millis(30));
                continue;
            };

            let (wu, hu) = (w as usize, h as usize);
            canvas.clear();
            canvas.resize(wu * hu * 4, 0);

            let remove = key.remove_background.load(Ordering::SeqCst);
            let reference = if remove { key.reference() } else { None };
            let keyed = reference.is_some() && !frame.is_empty();
            if keyed != last_keyed {
                keyer.reset();
                last_keyed = keyed;
            }
            let show_border = !keyed
                || hovered
                || key.show_border_when_keyed.load(Ordering::SeqCst);

            let has_frame = !frame.is_empty() && frame.len() == (sw as usize) * (sh as usize) * 3;
            if has_frame {
                let (swu, shu) = (sw as usize, sh as usize);
                let alpha_src: Option<Vec<u8>> = match reference.as_ref() {
                    Some(r) if r.mean.len() == frame.len() => {
                        let tol = key.tolerance.load(Ordering::SeqCst);
                        let sm = key.smoothing.load(Ordering::SeqCst);
                        Some(keyer.process(&frame, r, swu, shu, tol, sm).to_vec())
                    }
                    _ => None,
                };
                for y in 0..hu {
                    let (_, fy) = source_coord(0, y as i32, w, h, sw, sh, c.zoom);
                    let mut sy = nearest_index(fy, shu);
                    if c.mirror_v {
                        sy = shu - 1 - sy;
                    }
                    for x in 0..wu {
                        let (fx, _) = source_coord(x as i32, 0, w, h, sw, sh, c.zoom);
                        let mut sx = nearest_index(fx, swu);
                        if c.mirror_h {
                            sx = swu - 1 - sx;
                        }
                        let si = sy * swu + sx;
                        let di = (y * wu + x) * 4;
                        let shape_a = shape_coverage(c.shape, x as i32, y as i32, w, h) as u32;
                        if shape_a == 0 {
                            continue;
                        }
                        let key_a = alpha_src.as_ref().map(|m| m[si] as u32).unwrap_or(255);
                        let mut a = (key_a * shape_a + 127) / 255;
                        let mut b = frame[si * 3] as u32;
                        let mut g = frame[si * 3 + 1] as u32;
                        let mut r = frame[si * 3 + 2] as u32;
                        if border_band(c.shape, x as i32, y as i32, w, h) {
                            if show_border {
                                // Opaque accent border (#3DAEE9) keeps the edge grabbable for drag/resize.
                                b = 0xE9;
                                g = 0xAE;
                                r = 0x3D;
                                a = shape_a;
                            } else if a < 1 {
                                // Invisible but non-zero alpha keeps transparent edges hittable for resizing.
                                a = 1;
                            }
                        }
                        let mut px = [b as u8, g as u8, r as u8, a as u8];
                        bg_key::premultiply_bgra(&mut px);
                        canvas[di..di + 4].copy_from_slice(&px);
                    }
                }
            } else {
                let label_bg = [0x1Eu8, 0x1E, 0x1E];
                for y in 0..hu {
                    for x in 0..wu {
                        let shape_a = shape_coverage(c.shape, x as i32, y as i32, w, h) as u32;
                        let di = (y * wu + x) * 4;
                        canvas[di] = ((label_bg[0] as u32 * shape_a + 127) / 255) as u8;
                        canvas[di + 1] = ((label_bg[1] as u32 * shape_a + 127) / 255) as u8;
                        canvas[di + 2] = ((label_bg[2] as u32 * shape_a + 127) / 255) as u8;
                        canvas[di + 3] = shape_a as u8;
                    }
                }
                let _ = err;
            }

            match key.phase.load(Ordering::SeqCst) {
                1 => draw_capture_badge(
                    &mut canvas,
                    wu,
                    hu,
                    Some(key.countdown_remaining.load(Ordering::SeqCst)),
                ),
                2 => draw_capture_badge(&mut canvas, wu, hu, None),
                _ => {}
            }

            std::ptr::copy_nonoverlapping(canvas.as_ptr(), surf.bits, canvas.len());
            let size = SIZE { cx: w, cy: h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&size),
                Some(surf.dc),
                Some(&src_pt),
                windows::Win32::Foundation::COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }

        if let Some(mut s) = surface.take() {
            s.destroy();
        }
        let _ = DestroyWindow(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dshow_video_extracts_webcam_name() {
        let sample = r#"
[in#0 @ 0x1] "Logi C615 HD WebCam" (video)
[in#0 @ 0x1]   Alternative name "@device_pnp_..."
[in#0 @ 0x1] "Microphone (Yeti Stereo Microphone)" (audio)
"#;
        assert_eq!(
            parse_dshow_video_devices(sample),
            vec!["Logi C615 HD WebCam".to_string()]
        );
    }

    #[test]
    fn corner_position_places_window_in_all_four_corners() {
        let tl = corner_position(0, 0, 1920, 1080, 280, 210, CameraCorner::TopLeft);
        let tr = corner_position(0, 0, 1920, 1080, 280, 210, CameraCorner::TopRight);
        let bl = corner_position(0, 0, 1920, 1080, 280, 210, CameraCorner::BottomLeft);
        let br = corner_position(0, 0, 1920, 1080, 280, 210, CameraCorner::BottomRight);
        assert!(tl.0 < tr.0 && tl.1 == tr.1);
        assert!(bl.0 < br.0 && bl.1 == br.1);
        assert!(tl.1 < bl.1);
    }

    #[test]
    fn shape_coverage_matches_rectangle_ellipse_circle() {
        assert_eq!(shape_coverage(ViewShape::Rectangle, 0, 0, 280, 210), 255);
        assert_eq!(shape_coverage(ViewShape::Ellipse, 140, 105, 280, 210), 255);
        assert_eq!(shape_coverage(ViewShape::Ellipse, 0, 0, 280, 210), 0);
        assert_eq!(shape_coverage(ViewShape::Circle, 140, 105, 280, 210), 255);
        assert_eq!(shape_coverage(ViewShape::Circle, 10, 105, 280, 210), 0);
        assert!(border_band(ViewShape::Rectangle, 1, 50, 280, 210));
        assert!(!border_band(ViewShape::Rectangle, 50, 50, 280, 210));
        assert!(border_band(ViewShape::Circle, 140, 1, 280, 210));
    }
}

#[cfg(test)]
mod viewer_shape_tests {
    use super::*;

    #[test]
    fn circle_and_oval_masks_are_antialiased() {
        // Circle in a square: center opaque, corners transparent, edge partially covered.
        assert_eq!(shape_coverage(ViewShape::Circle, 150, 150, 300, 300), 255);
        assert_eq!(shape_coverage(ViewShape::Circle, 0, 0, 300, 300), 0);
        assert_eq!(shape_coverage(ViewShape::Circle, 299, 0, 300, 300), 0);
        let edge: Vec<u8> = (140..150).map(|x| shape_coverage(ViewShape::Circle, x, 0, 300, 300)).collect();
        assert!(edge.iter().any(|&a| a > 0 && a < 255), "{:?}", edge);
        // Circle ignores a non-square window by inscribing the smaller side.
        assert_eq!(shape_coverage(ViewShape::Circle, 10, 105, 280, 210), 0);
        assert_eq!(shape_coverage(ViewShape::Circle, 36, 105, 280, 210), 255);

        // Oval with independent width/height: a portrait oval (200x360).
        assert_eq!(shape_coverage(ViewShape::Ellipse, 100, 180, 200, 360), 255);
        assert_eq!(shape_coverage(ViewShape::Ellipse, 100, 2, 200, 360), 255);
        assert_eq!(shape_coverage(ViewShape::Ellipse, 2, 2, 200, 360), 0);
        assert_eq!(shape_coverage(ViewShape::Ellipse, 2, 180, 200, 360), 255);
        let row: Vec<u8> = (30..45).map(|x| shape_coverage(ViewShape::Ellipse, x, 40, 200, 360)).collect();
        assert!(row.windows(2).all(|p| p[0] <= p[1]), "{:?}", row);
        assert!(row.iter().any(|&a| a > 0 && a < 255), "{:?}", row);
    }

    #[test]
    fn center_crop_keeps_scale_when_viewer_is_resized() {
        let (sw, sh) = (640u32, 480u32);
        assert_eq!(view_scale(100), 1.0);
        // Same source point sits at the center of both viewers.
        let a = source_coord(199, 149, 400, 300, sw, sh, 100);
        let b = source_coord(99, 129, 200, 260, sw, sh, 100);
        assert!((a.0 - 319.5).abs() < 0.01 && (a.1 - 239.5).abs() < 0.01, "{:?}", a);
        assert!((b.0 - 319.5).abs() < 0.01 && (b.1 - 239.5).abs() < 0.01, "{:?}", b);
        // Adjacent pixels stay one source pixel apart (no stretching), and an offset
        // from the center maps to the same source pixel in both sizes.
        let a1 = source_coord(200, 149, 400, 300, sw, sh, 100);
        assert!((a1.0 - a.0 - 1.0).abs() < 1e-4);
        let ao = source_coord(199 + 40, 149 - 25, 400, 300, sw, sh, 100);
        let bo = source_coord(99 + 40, 129 - 25, 200, 260, sw, sh, 100);
        assert!((ao.0 - bo.0).abs() < 1e-4 && (ao.1 - bo.1).abs() < 1e-4);
        // Narrow portrait oval: horizontal surroundings cropped, vertical partly cropped.
        let left = source_coord(0, 130, 200, 260, sw, sh, 100);
        assert!((left.0 - 220.5).abs() < 0.01, "{:?}", left);
    }

    #[test]
    fn rim_drag_resizes_circle_square_and_oval_freely() {
        assert_eq!(rim_zone(ViewShape::Circle, 150, 3, 300, 300), RimZone::Top);
        assert_eq!(rim_zone(ViewShape::Circle, 296, 150, 300, 300), RimZone::Right);
        assert_eq!(rim_zone(ViewShape::Circle, 150, 150, 300, 300), RimZone::Move);
        assert_eq!(rim_zone(ViewShape::Ellipse, 3, 180, 200, 360), RimZone::Left);
        assert_eq!(rim_zone(ViewShape::Rectangle, 297, 197, 300, 200), RimZone::BottomRight);

        // Circle: dragging the right edge keeps it square and keeps the left edge fixed.
        let c = resize_from_drag(ViewShape::Circle, RimZone::Right, (100, 100, 300, 300), -80, 0, 100);
        assert_eq!(c, (100, 140, 220, 220));
        // Circle: dragging the bottom edge keeps the top fixed and stays centered horizontally.
        let c = resize_from_drag(ViewShape::Circle, RimZone::Bottom, (100, 100, 300, 300), 0, 50, 100);
        assert_eq!(c, (75, 100, 350, 350));
        // Circle: top-left corner drag keeps the bottom-right corner fixed.
        let c = resize_from_drag(ViewShape::Circle, RimZone::TopLeft, (100, 100, 300, 300), 40, 10, 100);
        assert_eq!(c, (140, 140, 260, 260));

        // Oval: left/right change width only, top/bottom change height only.
        let o = resize_from_drag(ViewShape::Ellipse, RimZone::Right, (100, 100, 300, 300), -100, 30, 100);
        assert_eq!(o, (100, 100, 200, 300));
        let o = resize_from_drag(ViewShape::Ellipse, RimZone::Top, (100, 100, 300, 300), 0, -60, 100);
        assert_eq!(o, (100, 40, 300, 360));
        let o = resize_from_drag(ViewShape::Ellipse, RimZone::BottomLeft, (100, 100, 300, 300), 50, 40, 100);
        assert_eq!(o, (150, 100, 250, 340));
        // Minimum size is enforced.
        let o = resize_from_drag(ViewShape::Ellipse, RimZone::Right, (100, 100, 300, 300), -500, 0, 100);
        assert_eq!(o.2, VIEW_MIN);
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    #[test]
    fn zoom_goes_down_to_fifteen_percent() {
        assert_eq!(CAMERA_ZOOM_MIN, 15);
        assert!((view_scale(15) - 0.15).abs() < 1e-6);
        assert!((view_scale(5) - 0.15).abs() < 1e-6);
        // At 15% the whole 640x480 frame fits in a 96x72 viewer.
        assert_eq!(max_viewer_size(ViewShape::Rectangle, 15, 640, 480), (96, 72));
        assert_eq!(max_viewer_size(ViewShape::Ellipse, 15, 640, 480), (96, 72));
        assert_eq!(max_viewer_size(ViewShape::Circle, 15, 640, 480), (72, 72));
        assert_eq!(max_viewer_size(ViewShape::Rectangle, 60, 640, 480), (384, 288));
        assert_eq!(max_viewer_size(ViewShape::Circle, 60, 640, 480), (288, 288));
    }

    #[test]
    fn default_zoom_shows_wider_view_than_one_to_one() {
        let (sw, sh) = (640u32, 480u32);
        assert!((view_scale(60) - 0.6).abs() < 1e-6);
        let left = source_coord(0, 0, 320, 240, sw, sh, 60).0;
        let right = source_coord(319, 0, 320, 240, sw, sh, 60).0;
        assert!((right - left) - 319.0 / 0.6 < 0.01 && (right - left) > 530.0, "{} {}", left, right);
        let l1 = source_coord(0, 0, 320, 240, sw, sh, 100).0;
        let r1 = source_coord(319, 0, 320, 240, sw, sh, 100).0;
        assert!((r1 - l1 - 319.0).abs() < 0.01);
        assert!((view_scale(150) - 1.5).abs() < 1e-6);
    }

    #[test]
    fn viewer_size_never_changes_effective_scale() {
        let (sw, sh) = (640u32, 480u32);
        for z in [15u32, 40, 60, 100, 175, 250] {
            let (mw, mh) = max_viewer_size(ViewShape::Rectangle, z, sw, sh);
            let sizes = [(VIEW_MIN, VIEW_MIN), (mw / 2, mh / 2), (mw - 1, mh), (mw, mh)];
            let step0 = source_coord(1, 0, mw, mh, sw, sh, z).0 - source_coord(0, 0, mw, mh, sw, sh, z).0;
            for (w, h) in sizes {
                let (w, h) = (w.max(VIEW_MIN), h.max(VIEW_MIN));
                let step = source_coord(1, 0, w, h, sw, sh, z).0 - source_coord(0, 0, w, h, sw, sh, z).0;
                assert!((step - 1.0 / view_scale(z)).abs() < 1e-4, "zoom {} size {}x{} step {}", z, w, h, step);
                assert!((step - step0).abs() < 1e-4);
                // Source pixels stay inside the frame: no black bars.
                let a = source_coord(0, 0, w, h, sw, sh, z);
                let b = source_coord(w - 1, h - 1, w, h, sw, sh, z);
                assert!(a.0 >= -0.01 && a.1 >= -0.01, "{:?}", a);
                assert!(b.0 <= sw as f32 + 0.01 && b.1 <= sh as f32 + 0.01, "{:?}", b);
            }
        }
    }

    #[test]
    fn expanding_past_camera_frame_clamps_instead_of_zooming() {
        // 60% zoom: max rectangle 384x288.
        let o = resize_from_drag(ViewShape::Ellipse, RimZone::Right, (100, 100, 300, 250), 900, 0, 60);
        assert_eq!((o.2, o.3), (384, 250));
        let o = resize_from_drag(ViewShape::Rectangle, RimZone::Bottom, (100, 100, 300, 250), 0, 900, 60);
        assert_eq!((o.2, o.3), (300, 288));
        let c = resize_from_drag(ViewShape::Circle, RimZone::Right, (100, 100, 250, 250), 900, 0, 60);
        assert_eq!((c.2, c.3), (288, 288));
        assert_eq!(clamp_viewer_size(ViewShape::Rectangle, 800, 800, 60, 640, 480), (384, 288));
        assert_eq!(clamp_viewer_size(ViewShape::Circle, 800, 800, 100, 640, 480), (480, 480));
        // Scale is unchanged by the attempted expansion.
        assert!((view_scale(60) - 0.6).abs() < 1e-6);
    }

    #[test]
    fn camera_resolution_parses_and_rejects_invalid() {
        assert_eq!(parse_camera_resolution("1280x720"), Some((1280, 720)));
        assert_eq!(parse_camera_resolution(" 640X480 "), Some((640, 480)));
        assert_eq!(parse_camera_resolution("320x240"), Some((320, 240)));
        assert!(parse_camera_resolution("").is_none());
        assert!(parse_camera_resolution("abc").is_none());
        assert!(parse_camera_resolution("8x8").is_none());
    }

    #[test]
    fn nearest_camera_format_falls_back_when_exact_missing() {
        let offered = [(320, 240), (640, 480), (1280, 720)];
        assert_eq!(nearest_camera_format((640, 480), &offered), (640, 480));
        assert_eq!(nearest_camera_format((800, 600), &offered), (640, 480));
        assert_eq!(nearest_camera_format((1920, 1080), &offered), (1280, 720));
        assert_eq!(nearest_camera_format((1280, 720), &[]), (1280, 720));
    }

    #[test]
    fn parse_dshow_camera_formats_reads_size_tokens() {
        let sample = r#"
[dshow @ 0x1]   pixel_format=yuyv422  min s=640x480 fps=30 max s=640x480 fps=30
[dshow @ 0x1]   vcodec=mjpeg  min s=1280x720 fps=30 max s=1280x720 fps=30
[dshow @ 0x1]   vcodec=mjpeg  min s=320x240 fps=30 max s=320x240 fps=30
"#;
        let formats = parse_dshow_camera_formats(sample);
        assert!(formats.contains(&(640, 480)));
        assert!(formats.contains(&(1280, 720)));
        assert!(formats.contains(&(320, 240)));
    }

    #[test]
    fn zooming_out_clamps_oversized_viewer_to_camera_frame() {
        // oiewer 384x288 at 60% fills the frame; zooming out to 40% allows at most 256x192.
        assert_eq!(clamp_viewer_size(ViewShape::Rectangle, 384, 288, 40, 640, 480), (256, 192));
        assert_eq!(clamp_viewer_size(ViewShape::Ellipse, 384, 150, 40, 640, 480), (256, 150));
        assert_eq!(clamp_viewer_size(ViewShape::Circle, 288, 288, 40, 640, 480), (192, 192));
        assert_eq!(clamp_viewer_size(ViewShape::Rectangle, 384, 288, 15, 640, 480), (96, 72));
        // Zooming in never shrinks a viewer that still fits.
        assert_eq!(clamp_viewer_size(ViewShape::Rectangle, 300, 200, 100, 640, 480), (300, 200));
    }
}
