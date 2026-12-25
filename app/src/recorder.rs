//! Recorder thread: captures frames, applies Showclick/Halo/Camera PiP,
//! records Microphone (WASAPI) and/or System Sound (WASAPI loopback),
//! and pipes frames into the bundled FFmpeg encoder while recording.

use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use jpeg_encoder::{ColorType, Encoder};

use crate::avi::AviWriter;
use crate::camera::enumerate_video_devices;
use crate::capture::{resolve_target_rect, CaptureSession, CaptureTarget};
use crate::pause_gate::PauseGate;
use crate::encode::{
    cpu_fallback_encoder, encoder_capabilities, gif_palettegen_args, gif_paletteuse_args, hide_console,
    mux_audio_args, resolve_runtime_encoder, resolve_runtime_encoder_for_size, run_ffmpeg, LiveEncoder,
};
pub use crate::ffmpeg::find_ffmpeg;
use crate::settings::{
    output_filename, seconds_until_scheduled_start, Container, DateTimeParts, Settings,
};
use crate::visual_aids::{apply_cursor_effects, ClickTracker};
use crate::wasapi_loopback::WasapiLoopbackCapture;
use crate::wasapi_mic::{enumerate_capture_devices, match_capture_device, WasapiMicCapture};

const JPEG_QUALITY: u32 = 85;

#[derive(Clone, Debug)]
pub enum Command {
    Start,
    Pause,
    Continue,
    Stop,
}

#[derive(Clone, Debug)]
pub enum Event {
    State(RecorderState),
    Countdown(u32),
    Elapsed(Duration),
    FrameCount(u32),
    Saved(PathBuf),
    Message(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecorderState {
    Ready,
    Scheduled,
    Countdown,
    Recording,
    Paused,
    Stopping,
}

pub struct RecorderHandle {
    pub tx: Sender<Command>,
    pub rx: Receiver<Event>,
    pub join: Option<thread::JoinHandle<()>>,
}

pub fn probe_ffmpeg_encoders() -> Vec<String> {
    let Some(ffmpeg) = find_ffmpeg() else {
        return Vec::new();
    };
    encoder_capabilities(&ffmpeg).available
}

pub fn enumerate_audio_devices() -> Vec<String> {
    let wasapi = enumerate_capture_devices();
    if !wasapi.is_empty() {
        return wasapi;
    }
    let Some(ffmpeg) = find_ffmpeg() else {
        return Vec::new();
    };
    let mut cmd = ProcessCommand::new(&ffmpeg);
    cmd.args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"]);
    hide_console(&mut cmd);
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_dshow_audio_devices(&stderr)
}

pub fn enumerate_cameras() -> Vec<String> {
    match find_ffmpeg() {
        Some(ffmpeg) => enumerate_video_devices(&ffmpeg),
        None => Vec::new(),
    }
}

fn parse_dshow_audio_devices(stderr: &str) -> Vec<String> {
    let mut devices = Vec::new();
    let mut in_audio_section = false;
    for line in stderr.lines() {
        if line.contains("DirectShow audio devices") {
            in_audio_section = true;
            continue;
        }
        if line.contains("DirectShow video devices") {
            in_audio_section = false;
            continue;
        }
        if line.contains("Alternative name") {
            continue;
        }
        let is_audio_line =
            line.contains("(audio)") || (in_audio_section && !line.contains("(video)"));
        if !is_audio_line {
            continue;
        }
        if let Some(start) = line.find('"') {
            if let Some(end) = line[start + 1..].find('"') {
                let name = line[start + 1..start + 1 + end].trim();
                if !name.is_empty() && !devices.iter().any(|d| d == name) {
                    devices.push(name.to_string());
                }
            }
        }
    }
    devices
}

pub fn spawn_recorder(settings: Settings, selected_window: Option<isize>) -> RecorderHandle {
    let (cmd_tx, cmd_rx) = channel::<Command>();
    let (evt_tx, evt_rx) = channel::<Event>();
    let join = thread::spawn(move || recorder_loop(settings, selected_window, cmd_rx, evt_tx));
    RecorderHandle {
        tx: cmd_tx,
        rx: evt_rx,
        join: Some(join),
    }
}

fn recorder_loop(
    settings: Settings,
    selected_window: Option<isize>,
    cmd_rx: Receiver<Command>,
    evt_tx: Sender<Event>,
) {
    let mut paused = false;
    let mut active = false;
    let mut writer: Option<AviWriter> = None;
    let mut live: Option<LiveEncoder> = None;
    let mut avi_path: Option<PathBuf> = None;
    let mut video_tmp: Option<PathBuf> = None;
    let mut mic_cap: Option<WasapiMicCapture> = None;
    let mut sys_cap: Option<WasapiLoopbackCapture> = None;
    let pause_gate = PauseGate::new();
    let mut capture_session = CaptureSession::new();
    let mut logged_backend = false;
    let mut click_tracker: Option<ClickTracker> = None;
    let mut start_time: Option<Instant> = None;
    let mut paused_total = Duration::ZERO;
    let mut pause_started: Option<Instant> = None;
    let mut frame_count = 0u32;
    let mut target: Option<(CaptureTarget, i32, i32)> = None;
    let mut timer_limit: Option<Duration> = None;
    let mut frame_size: Option<(u32, u32)> = None;

    let fps = settings.fps.clamp(5, 60);
    let frame_period = Duration::from_micros(1_000_000 / fps as u64);

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Command::Start => {
                    if active {
                        continue;
                    }
                    let folder = settings.video_folder.clone();
                    if let Err(e) = std::fs::create_dir_all(&folder) {
                        let _ = evt_tx.send(Event::Message(format!("create video folder: {}", e)));
                        let _ = evt_tx.send(Event::State(RecorderState::Ready));
                        return;
                    }

                    if settings.start_at_enabled {
                        let now = DateTimeParts::now_local();
                        let wait_secs = seconds_until_scheduled_start(
                            now.hour,
                            now.minute,
                            now.second,
                            settings.start_at_hour,
                            settings.start_at_minute,
                        );
                        if wait_secs > 0 {
                            let _ = evt_tx.send(Event::State(RecorderState::Scheduled));
                            let _ = evt_tx.send(Event::Message(format!(
                                "Scheduled for {:02}:{:02} (waiting {}s)...",
                                settings.start_at_hour, settings.start_at_minute, wait_secs
                            )));
                            let deadline = Instant::now() + Duration::from_secs(wait_secs);
                            while Instant::now() < deadline {
                                if let Ok(c) = cmd_rx.try_recv() {
                                    if matches!(c, Command::Stop) {
                                        let _ = evt_tx.send(Event::State(RecorderState::Ready));
                                        return;
                                    }
                                }
                                thread::sleep(Duration::from_millis(100));
                            }
                        }
                    }

                    let countdown = settings.countdown_seconds.min(10);
                    if countdown > 0 {
                        let _ = evt_tx.send(Event::State(RecorderState::Countdown));
                        let mut stopped_during_countdown = false;
                        for sec in (1..=countdown).rev() {
                            let _ = evt_tx.send(Event::Countdown(sec));
                            let tick_end = Instant::now() + Duration::from_secs(1);
                            while Instant::now() < tick_end {
                                if let Ok(c) = cmd_rx.try_recv() {
                                    if matches!(c, Command::Stop) {
                                        stopped_during_countdown = true;
                                        break;
                                    }
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                            if stopped_during_countdown {
                                break;
                            }
                        }
                        let _ = evt_tx.send(Event::Countdown(0));
                        if stopped_during_countdown {
                            let _ = evt_tx.send(Event::State(RecorderState::Ready));
                            return;
                        }
                    }

                    let dt = DateTimeParts::now_local();
                    let stamp = format!("{}-{}", std::process::id(), dt.hour * 3600 + dt.minute * 60 + dt.second);
                    let path = if settings.container == Container::Avi {
                        folder.join(output_filename(&dt, "avi"))
                    } else {
                        std::env::temp_dir().join(format!("reckit-live-{}.{}", stamp, intermediate_ext(&settings)))
                    };

                    let (resolved, rx, ry) = match build_resolved_target(&settings, selected_window) {
                        Ok((t, x, y, desc)) => {
                            let _ = evt_tx.send(Event::Message(desc));
                            (t, x, y)
                        }
                        Err(e) => {
                            let _ = evt_tx.send(Event::Message(format!("capture target error: {}", e)));
                            let _ = evt_tx.send(Event::State(RecorderState::Ready));
                            return;
                        }
                    };
                    target = Some((resolved, rx, ry));

                    if !settings.mute && settings.container != Container::Avi && settings.container != Container::Gif {
                        if settings.system_sound {
                            let sys_wav = std::env::temp_dir()
                                .join(format!("reckit-sys-{}.wav", stamp));
                            match WasapiLoopbackCapture::start(sys_wav, pause_gate.clone()) {
                                Ok(cap) => {
                                    let _ = evt_tx.send(Event::Message("System sound (WASAPI loopback) active".to_string()));
                                    sys_cap = Some(cap);
                                }
                                Err(e) => {
                                    let _ = evt_tx.send(Event::Message(format!("System sound unavailable: {}", e)));
                                }
                            }
                        }
                        if settings.microphone {
                            let devices = enumerate_audio_devices();
                            let device = match_capture_device(&settings.audio_device, &devices);
                            if let Some(dev) = device {
                                let mic_wav = std::env::temp_dir()
                                    .join(format!("reckit-mic-{}.wav", stamp));
                                match WasapiMicCapture::start(mic_wav, Some(dev.clone()), pause_gate.clone()) {
                                    Ok(cap) => {
                                        let _ = evt_tx.send(Event::Message(format!("Microphone (WASAPI) active: {}", dev)));
                                        mic_cap = Some(cap);
                                    }
                                    Err(e) => {
                                        let _ = evt_tx.send(Event::Message(format!("Microphone unavailable: {}", e)));
                                    }
                                }
                            } else {
                                let _ = evt_tx.send(Event::Message("No microphone detected".to_string()));
                            }
                        }
                    }

                    if settings.showclick_on {
                        click_tracker = Some(ClickTracker::start());
                    }
                    if settings.container == Container::Avi {
                        let _ = evt_tx.send(Event::Message("Encoder: MJPEG AVI".to_string()));
                    } else {
                        let choice = resolve_runtime_encoder(&settings);
                        let _ = evt_tx.send(Event::Message(format!("Encoder: {}", choice.label)));
                    }
                    let _ = evt_tx.send(Event::State(RecorderState::Recording));
                    active = true;
                    paused = false;
                    pause_gate.resume();
                    logged_backend = false;
                    start_time = Some(Instant::now());
                    paused_total = Duration::ZERO;
                    pause_started = None;
                    frame_count = 0;
                    frame_size = None;
                    timer_limit = if settings.stop_recording_after {
                        let secs = settings.stop_after_hours as u64 * 3600
                            + settings.stop_after_minutes as u64 * 60
                            + settings.stop_after_seconds as u64;
                        if secs > 0 { Some(Duration::from_secs(secs)) } else { None }
                    } else {
                        None
                    };
                    let _ = evt_tx.send(Event::FrameCount(0));
                    let _ = evt_tx.send(Event::Elapsed(Duration::ZERO));
                    writer = None;
                    live = None;
                    if settings.container == Container::Avi {
                        avi_path = Some(path);
                        video_tmp = None;
                    } else {
                        avi_path = None;
                        video_tmp = Some(path);
                    }
                }
                Command::Pause => {
                    if active && !paused {
                        paused = true;
                        pause_gate.pause();
                        pause_started = Some(Instant::now());
                        let _ = evt_tx.send(Event::State(RecorderState::Paused));
                    }
                }
                Command::Continue => {
                    if active && paused {
                        paused = false;
                        pause_gate.resume();
                        if let Some(ps) = pause_started.take() {
                            paused_total += ps.elapsed();
                        }
                        let _ = evt_tx.send(Event::State(RecorderState::Recording));
                    }
                }
                Command::Stop => {
                    if active {
                        let _ = evt_tx.send(Event::State(RecorderState::Stopping));
                        let mut total_paused = paused_total;
                        if let Some(ps) = pause_started.take() {
                            total_paused += ps.elapsed();
                        }
                        let final_elapsed = start_time
                            .map(|s| s.elapsed().saturating_sub(total_paused))
                            .unwrap_or(Duration::ZERO);
                        if frame_count == 0 {
                            if let Some((t, rx, ry)) = target.as_ref() {
                                if capture_and_store_frame(
                                    &settings,
                                    t,
                                    *rx,
                                    *ry,
                                    click_tracker.as_ref(),
                                    &mut writer,
                                    &mut live,
                                    avi_path.as_ref(),
                                    video_tmp.as_ref(),
                                    fps,
                                    &mut frame_size,
                                    &mut frame_count,
                                    &evt_tx,
                                    &mut capture_session,
                                    &mut logged_backend,
                                ) {
                                    let _ = evt_tx.send(Event::FrameCount(frame_count));
                                }
                            }
                        }
                        drop(click_tracker.take());
                        let mut audio_wavs = Vec::new();
                        if let Some(p) = sys_cap.take().and_then(|c| c.stop()) {
                            audio_wavs.push(p);
                        }
                        if let Some(p) = mic_cap.take().and_then(|c| c.stop()) {
                            audio_wavs.push(p);
                        }
                        finish_recording(
                            &settings,
                            writer.take(),
                            live.take(),
                            avi_path.take(),
                            video_tmp.take(),
                            audio_wavs,
                            frame_count,
                            final_elapsed,
                            fps,
                            &evt_tx,
                        );
                        let _ = evt_tx.send(Event::State(RecorderState::Ready));
                        return;
                    } else {
                        let _ = evt_tx.send(Event::State(RecorderState::Ready));
                        return;
                    }
                }
            }
        }

        if active && !paused {
            let now = Instant::now();
            let elapsed = start_time
                .map(|s| now.duration_since(s).saturating_sub(paused_total))
                .unwrap_or(Duration::ZERO);
            let _ = evt_tx.send(Event::Elapsed(elapsed));

            if let Some(limit) = timer_limit {
                if elapsed >= limit {
                    let _ = evt_tx.send(Event::Message("Auto-stop timer reached.".to_string()));
                    let _ = evt_tx.send(Event::State(RecorderState::Stopping));
                    drop(click_tracker.take());
                    let mut audio_wavs = Vec::new();
                    if let Some(p) = sys_cap.take().and_then(|c| c.stop()) {
                        audio_wavs.push(p);
                    }
                    if let Some(p) = mic_cap.take().and_then(|c| c.stop()) {
                        audio_wavs.push(p);
                    }
                    finish_recording(
                        &settings,
                        writer.take(),
                        live.take(),
                        avi_path.take(),
                        video_tmp.take(),
                        audio_wavs,
                        frame_count,
                        elapsed,
                        fps,
                        &evt_tx,
                    );
                    let _ = evt_tx.send(Event::State(RecorderState::Ready));
                    return;
                }
            }

            let frame_start = Instant::now();
            if let Some((t, rx, ry)) = target.as_ref() {
                if capture_and_store_frame(
                    &settings,
                    t,
                    *rx,
                    *ry,
                    click_tracker.as_ref(),
                    &mut writer,
                    &mut live,
                    avi_path.as_ref(),
                    video_tmp.as_ref(),
                    fps,
                    &mut frame_size,
                    &mut frame_count,
                    &evt_tx,
                    &mut capture_session,
                    &mut logged_backend,
                ) {
                    let _ = evt_tx.send(Event::FrameCount(frame_count));
                }
            }
            let remaining = frame_period.saturating_sub(frame_start.elapsed());
            if !remaining.is_zero() {
                thread::sleep(remaining);
            }
        } else {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn intermediate_ext(settings: &Settings) -> &'static str {
    match settings.container {
        Container::Webm => "webm",
        Container::Mkv | Container::Gif => "mkv",
        Container::Mov => "mov",
        _ => "mp4",
    }
}

fn write_live_frame(
    settings: &Settings,
    live: &mut Option<LiveEncoder>,
    video_tmp: Option<&PathBuf>,
    frame: &crate::capture::Frame,
    fps: u32,
    frame_size: &mut Option<(u32, u32)>,
    evt_tx: &Sender<Event>,
) -> Result<(), String> {
    if live.is_none() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return Err("ffmpeg not found; cannot start live encode".into());
        };
        let Some(output) = video_tmp.cloned() else {
            return Err("missing live encode output path".into());
        };
        let mut choice = resolve_runtime_encoder_for_size(settings, Some((frame.width, frame.height)));
        if settings.container == Container::Gif {
            choice.video_encoder = "libx264".into();
            choice.hardware = false;
            choice.label = "libx264 (GIF intermediate)".into();
        } else if choice.label.contains("below NVENC minimum") {
            let _ = evt_tx.send(Event::Message(format!("Encoder: {}", choice.label)));
        }
        match LiveEncoder::start(&ffmpeg, settings, frame.width, frame.height, fps, &choice.video_encoder, output.clone()) {
            Ok(enc) => {
                *live = Some(enc);
                *frame_size = Some((frame.width, frame.height));
            }
            Err(e) if choice.hardware => {
                let fallback = cpu_fallback_encoder(settings);
                let _ = evt_tx.send(Event::Message(format!(
                    "{} failed to start ({e}); falling back to {}",
                    choice.video_encoder, fallback.video_encoder
                )));
                let enc = LiveEncoder::start(
                    &ffmpeg,
                    settings,
                    frame.width,
                    frame.height,
                    fps,
                    &fallback.video_encoder,
                    output,
                )?;
                *live = Some(enc);
                *frame_size = Some((frame.width, frame.height));
            }
            Err(e) => return Err(e),
        }
    }
    if let Some((w, h)) = *frame_size {
        if frame.width != w || frame.height != h {
            return Err("capture size changed during recording".into());
        }
    }
    live.as_mut()
        .ok_or_else(|| "live encoder missing".to_string())?
        .write_bgra(&frame.bgra)
}

fn build_resolved_target(
    settings: &Settings,
    selected_window: Option<isize>,
) -> Result<(CaptureTarget, i32, i32, String), String> {
    let raw = match settings.capture_mode {
        crate::settings::CaptureMode::Fullscreen => CaptureTarget::Fullscreen(settings.monitor_index),
        crate::settings::CaptureMode::Window => CaptureTarget::Window(selected_window),
        crate::settings::CaptureMode::Area => CaptureTarget::Area {
            x: settings.area_x,
            y: settings.area_y,
            w: settings.area_w,
            h: settings.area_h,
        },
    };
    let (x, y, w, h) = resolve_target_rect(&raw).map_err(|e| e.0)?;
    Ok((
        CaptureTarget::Area { x, y, w, h },
        x,
        y,
        format!("Recording {}x{} at ({}, {})", w, h, x, y),
    ))
}

fn capture_and_store_frame(
    settings: &Settings,
    target: &CaptureTarget,
    rx: i32,
    ry: i32,
    click_tracker: Option<&ClickTracker>,
    writer: &mut Option<AviWriter>,
    live: &mut Option<LiveEncoder>,
    avi_path: Option<&PathBuf>,
    video_tmp: Option<&PathBuf>,
    fps: u32,
    frame_size: &mut Option<(u32, u32)>,
    frame_count: &mut u32,
    evt_tx: &Sender<Event>,
    session: &mut CaptureSession,
    logged_backend: &mut bool,
) -> bool {
    match session.capture(target, settings.record_mouse_cursor) {
        Ok(frame) if !*logged_backend => {
            *logged_backend = true;
            let _ = evt_tx.send(Event::Message(format!(
                "Capture backend: {}",
                session.backend_label()
            )));
            store_captured_frame(
                settings, rx, ry, click_tracker, writer, live, avi_path, video_tmp, fps, frame_size,
                frame_count, evt_tx, frame,
            )
        }
        Ok(frame) => store_captured_frame(
            settings, rx, ry, click_tracker, writer, live, avi_path, video_tmp, fps, frame_size,
            frame_count, evt_tx, frame,
        ),
        Err(e) => {
            let _ = evt_tx.send(Event::Message(format!("capture: {}", e)));
            false
        }
    }
}

fn store_captured_frame(
    settings: &Settings,
    rx: i32,
    ry: i32,
    click_tracker: Option<&ClickTracker>,
    writer: &mut Option<AviWriter>,
    live: &mut Option<LiveEncoder>,
    avi_path: Option<&PathBuf>,
    video_tmp: Option<&PathBuf>,
    fps: u32,
    frame_size: &mut Option<(u32, u32)>,
    frame_count: &mut u32,
    evt_tx: &Sender<Event>,
    mut frame: crate::capture::Frame,
) -> bool {
    if settings.showclick_halo || settings.showclick_on {
        apply_cursor_effects(&mut frame, rx, ry, settings, click_tracker);
    }
    if settings.container == Container::Avi {
        if writer.is_none() {
            if let Some(p) = avi_path {
                match AviWriter::new(p, frame.width, frame.height, fps) {
                    Ok(w) => *writer = Some(w),
                    Err(e) => {
                        let _ = evt_tx.send(Event::Message(format!("avi create: {}", e)));
                        return false;
                    }
                }
            }
        }
        match encode_jpeg(&frame, JPEG_QUALITY) {
            Ok(bytes) => {
                if let Some(w) = writer.as_mut() {
                    if let Err(e) = w.write_frame_jpeg(&bytes) {
                        let _ = evt_tx.send(Event::Message(format!("avi write: {}", e)));
                        return false;
                    }
                    *frame_count += 1;
                    return true;
                }
            }
            Err(e) => {
                let _ = evt_tx.send(Event::Message(format!("jpeg encode: {}", e)));
            }
        }
        false
    } else if let Err(e) = write_live_frame(
        settings,
        live,
        video_tmp,
        &frame,
        fps,
        frame_size,
        evt_tx,
    ) {
        let _ = evt_tx.send(Event::Message(e));
        false
    } else {
        *frame_count += 1;
        true
    }
}

fn encode_jpeg(frame: &crate::capture::Frame, quality: u32) -> Result<Vec<u8>, String> {
    let rgb = frame.to_rgb();
    let mut out = Vec::new();
    let encoder = Encoder::new(&mut out, quality.clamp(1, 100) as u8);
    encoder
        .encode(&rgb, frame.width as u16, frame.height as u16, ColorType::Rgb)
        .map_err(|e| format!("jpeg: {}", e))?;
    Ok(out)
}

fn finish_recording(
    settings: &Settings,
    writer: Option<AviWriter>,
    live: Option<LiveEncoder>,
    avi_path: Option<PathBuf>,
    video_tmp: Option<PathBuf>,
    audio_wavs: Vec<PathBuf>,
    frame_count: u32,
    elapsed: Duration,
    target_fps: u32,
    evt_tx: &Sender<Event>,
) {
    let cleanup_wavs = |wavs: &[PathBuf]| {
        for p in wavs {
            let _ = std::fs::remove_file(p);
        }
    };

    if settings.container == Container::Avi {
        let effective_fps = if elapsed.as_secs_f64() > 0.25 && frame_count > 1 {
            (frame_count as f64 / elapsed.as_secs_f64())
                .round()
                .clamp(1.0, 60.0) as u32
        } else {
            target_fps.max(1)
        };
        if let Some(mut w) = writer {
            w.set_fps(effective_fps);
            if let Err(e) = w.finish() {
                let _ = evt_tx.send(Event::Message(format!("avi finish: {}", e)));
            }
        }
        cleanup_wavs(&audio_wavs);
        match avi_path {
            Some(p) if frame_count > 0 => {
                let _ = evt_tx.send(Event::Saved(p));
            }
            Some(p) => {
                let _ = std::fs::remove_file(&p);
                let _ = evt_tx.send(Event::Message("No frames recorded.".to_string()));
            }
            None => {}
        }
        return;
    }

    let encoded = match live {
        Some(enc) => match enc.finish() {
            Ok(path) => path,
            Err(e) => {
                if let Some(p) = video_tmp {
                    let _ = std::fs::remove_file(p);
                }
                cleanup_wavs(&audio_wavs);
                let _ = evt_tx.send(Event::Message(e));
                return;
            }
        },
        None => {
            if let Some(p) = video_tmp {
                let _ = std::fs::remove_file(p);
            }
            cleanup_wavs(&audio_wavs);
            let _ = evt_tx.send(Event::Message("No frames recorded.".to_string()));
            return;
        }
    };

    if frame_count == 0 {
        let _ = std::fs::remove_file(&encoded);
        cleanup_wavs(&audio_wavs);
        let _ = evt_tx.send(Event::Message("No frames recorded.".to_string()));
        return;
    }

    let dt = DateTimeParts::now_local();
    let final_path = settings.video_folder.join(output_filename(&dt, settings.container.as_str()));
    let Some(ffmpeg) = find_ffmpeg() else {
        cleanup_wavs(&audio_wavs);
        let _ = evt_tx.send(Event::Message("ffmpeg not found after live encode".into()));
        return;
    };

    let result = if settings.container == Container::Gif {
        export_gif(&ffmpeg, &encoded, &final_path, settings.fps)
    } else if audio_wavs.is_empty() {
        if encoded == final_path {
            Ok(())
        } else {
            std::fs::rename(&encoded, &final_path)
                .or_else(|_| std::fs::copy(&encoded, &final_path).map(|_| ()))
                .map_err(|e| format!("save encoded video: {e}"))
        }
    } else {
        let wav_refs: Vec<&Path> = audio_wavs.iter().map(|p| p.as_path()).collect();
        let args = mux_audio_args(settings, &encoded, &wav_refs, &final_path);
        run_ffmpeg(&ffmpeg, &args)
    };

    let _ = std::fs::remove_file(&encoded);
    cleanup_wavs(&audio_wavs);
    match result {
        Ok(()) => {
            let _ = evt_tx.send(Event::Saved(final_path));
        }
        Err(e) => {
            let _ = evt_tx.send(Event::Message(e));
        }
    }
}

fn export_gif(ffmpeg: &Path, input: &Path, output: &Path, fps: u32) -> Result<(), String> {
    let palette = std::env::temp_dir().join(format!("reckit-palette-{}.png", std::process::id()));
    run_ffmpeg(ffmpeg, &gif_palettegen_args(input, &palette, fps))?;
    let result = run_ffmpeg(ffmpeg, &gif_paletteuse_args(input, &palette, output, fps));
    let _ = std::fs::remove_file(&palette);
    result
}

pub fn send_command(handle: &RecorderHandle, cmd: Command) {
    let _ = handle.tx.send(cmd);
}

pub fn drain_events(handle: &RecorderHandle) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(e) = handle.rx.try_recv() {
        out.push(e);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::{gif_palettegen_args, live_encode_args, mux_audio_args};
    use crate::settings::{AudioCodec, VideoCodec};

    #[test]
    fn encode_jpeg_produces_bytes() {
        let frame = crate::capture::Frame {
            width: 8,
            height: 8,
            bgra: vec![128; 8 * 8 * 4],
        };
        let bytes = encode_jpeg(&frame, 80).expect("encode");
        assert!(bytes.len() > 2);
        assert_eq!(bytes[0], 0xFF);
        assert_eq!(bytes[1], 0xD8);
    }

    #[test]
    fn recorder_records_and_saves() {
        let mut s = Settings::default();
        s.container = Container::Avi;
        s.fps = 10;
        s.capture_mode = crate::settings::CaptureMode::Area;
        s.area_x = 0;
        s.area_y = 0;
        s.area_w = 64;
        s.area_h = 48;
        s.video_folder = std::env::temp_dir().join(format!(
            "reckit-rec-test-{}",
            std::process::id()
        ));
        let handle = spawn_recorder(s, None);
        send_command(&handle, Command::Start);
        let mut saw_frame = false;
        for _ in 0..50 {
            thread::sleep(Duration::from_millis(50));
            let events = drain_events(&handle);
            if events.iter().any(|e| matches!(e, Event::FrameCount(n) if *n > 0)) {
                saw_frame = true;
                break;
            }
        }
        assert!(saw_frame, "recorder produced no frames before stop");
        send_command(&handle, Command::Stop);
        let mut saved = false;
        for _ in 0..50 {
            thread::sleep(Duration::from_millis(100));
            let events = drain_events(&handle);
            if events.iter().any(|e| matches!(e, Event::Saved(_))) {
                saved = true;
                break;
            }
        }
        assert!(saved);
        if let Some(j) = handle.join {
            let _ = j.join();
        }
    }

    #[test]
    fn ffmpeg_args_support_video_only_single_audio_and_dual_amix() {
        let mut s = Settings::default();
        s.container = Container::Mp4;
        s.video_codec = VideoCodec::X264;
        s.audio_codec = AudioCodec::Aac;

        let live = live_encode_args(&s, 1280, 720, 25, "libx264", Path::new("out.mp4"));
        assert!(live.contains(&"-an".to_string()));
        assert!(live.contains(&"yuv420p".to_string()));
        assert!(live.contains(&"tv".to_string()));
        assert!(live.contains(&"+faststart".to_string()));
        assert!(live.contains(&"pipe:0".to_string()));

        let args_one = mux_audio_args(&s, Path::new("video.mp4"), &[Path::new("sys.wav")], Path::new("out.mp4"));
        assert!(args_one.contains(&"copy".to_string()));
        assert!(args_one.contains(&"aac".to_string()));
        assert!(args_one.contains(&"1:a:0".to_string()));

        let args_two = mux_audio_args(
            &s,
            Path::new("video.mp4"),
            &[Path::new("sys.wav"), Path::new("mic.wav")],
            Path::new("out.mp4"),
        );
        assert!(args_two.contains(&"-filter_complex".to_string()));
        assert!(args_two.iter().any(|a| a.contains("amix=inputs=2")));
        assert!(args_two.contains(&"[aout]".to_string()));

        s.container = Container::Webm;
        let args_webm = live_encode_args(&s, 640, 360, 25, "libvpx", Path::new("out.webm"));
        assert!(args_webm.contains(&"libvpx".to_string()));
        let mux_webm = mux_audio_args(&s, Path::new("video.webm"), &[Path::new("sys.wav")], Path::new("out.webm"));
        assert!(mux_webm.contains(&"libopus".to_string()));
    }

    #[test]
    fn gif_export_args_use_palette_pipeline() {
        let gen = gif_palettegen_args(Path::new("in.mkv"), Path::new("palette.png"), 15);
        assert!(gen.iter().any(|a| a.contains("palettegen")));
    }

    #[test]
    fn parse_dshow_audio_devices_extracts_audio_names() {
        let sample = r#"
[in#0 @ 0x1] "Logi C615 HD WebCam" (video)
[in#0 @ 0x1] "Microphone (Yeti Stereo Microphone)" (audio)
[in#0 @ 0x1]   Alternative name "@device_cm_..."
"#;
        assert_eq!(
            parse_dshow_audio_devices(sample),
            vec!["Microphone (Yeti Stereo Microphone)".to_string()]
        );
    }

    #[test]
    fn build_resolved_target_respects_mode_switches() {
        let mut s = Settings::default();
        s.capture_mode = crate::settings::CaptureMode::Area;
        s.area_x = 120; s.area_y = 80; s.area_w = 640; s.area_h = 480;
        let (t_area, ax, ay, _) = build_resolved_target(&s, None).expect("area target");
        assert_eq!((ax, ay), (120, 80));
        match t_area { CaptureTarget::Area { x, y, w, h } => assert_eq!((x, y, w, h), (120, 80, 640, 480)), _ => panic!() }
        s.capture_mode = crate::settings::CaptureMode::Fullscreen;
        s.monitor_index = 0;
        let (t_full, _, _, _) = build_resolved_target(&s, None).expect("fullscreen target");
        match t_full { CaptureTarget::Area { w, h, .. } => assert!(w >= 640 && h >= 360), _ => panic!() }
    }

    #[test]
    fn pause_resume_audio_gating_stays_aligned_with_video() {
        use crate::pause_gate::{AvSyncClock, PauseGate};
        let gate = PauseGate::new();
        let mut clock = AvSyncClock::new(25, 48_000);
        let step = Duration::from_millis(8);
        for cycle in 0..4 {
            gate.resume();
            clock.resume();
            for _ in 0..25 {
                assert!(gate.should_write());
                clock.tick(step);
            }
            gate.pause();
            clock.pause();
            for _ in 0..10 {
                assert!(!gate.should_write());
                let (f, s) = clock.tick(step);
                assert_eq!((f, s), (0, 0), "cycle {cycle} wrote during pause");
            }
        }
        gate.resume();
        clock.resume();
        assert!(clock.video_frames() > 0);
        assert!(clock.audio_samples() > 0);
        assert!(clock.drift() <= Duration::from_millis(40));
    }
}
