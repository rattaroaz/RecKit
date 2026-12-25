#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod settings;
mod avi;
mod capture;
mod snapshot;
mod wasapi_loopback;
mod wasapi_mic;
mod audio_pcm;
mod pause_gate;
mod area_overlay;
mod visual_aids;
mod camera;
mod bg_key;
mod ffmpeg;
mod encode;
mod capture_backend;
mod recorder;
mod app_ui;
#[cfg(windows)]
mod dxgi_capture;
#[cfg(windows)]
mod wgc_capture;

use crate::avi::AviWriter;
use crate::capture::CaptureTarget;
use crate::settings::SnapshotFormat;

fn print_help() {
    println!("RecKit v0.4.0 usage:");
    println!("  RecKit            Launch GUI");
    println!("  RecKit --help     Print this help");
    println!("  RecKit --selftest Capture primary screen, write MJPEG AVI + PNG snapshot to temp dir");
}

fn selftest() -> Result<(), String> {
    capture::enable_dpi_awareness();
    settings::migrate_legacy_settings_dir();
    let dir = std::env::temp_dir().join("reckit-selftest");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create_dir_all: {e}"))?;

    let frame = capture::capture(&CaptureTarget::Fullscreen(0), false)
        .map_err(|e| format!("capture failed: {}", e.0))?;

    let avi_path = dir.join("selftest.avi");
    let mut writer = AviWriter::new(&avi_path, frame.width, frame.height, 10)
        .map_err(|e| format!("avi open: {e}"))?;

    let rgb = frame.to_rgb();
    for _ in 0..10 {
        let mut buf = Vec::new();
        let enc = jpeg_encoder::Encoder::new(&mut buf, 80);
        enc.encode(&rgb, frame.width as u16, frame.height as u16, jpeg_encoder::ColorType::Rgb)
            .map_err(|e| format!("jpeg encode: {e}"))?;
        writer.write_frame_jpeg(&buf).map_err(|e| format!("avi frame: {e}"))?;
    }
    writer.finish().map_err(|e| format!("avi finish: {e}"))?;

    let snap_path = snapshot::save_snapshot(&frame, &dir, SnapshotFormat::Png)
        .map_err(|e| format!("snapshot failed: {e}"))?;

    let avi_size = std::fs::metadata(&avi_path).map(|m| m.len()).unwrap_or(0);
    let snap_size = std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);
    println!("AVI: {} ({} bytes)", avi_path.display(), avi_size);
    println!("PNG: {} ({} bytes)", snap_path.display(), snap_size);
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(windows)]
    if args.iter().any(|a| a == "--help" || a == "-h" || a == "--selftest") {
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(
                windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--selftest") {
        match selftest() {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("selftest error: {e}");
                std::process::exit(1);
            }
        }
    }

    settings::migrate_legacy_settings_dir();
    let _ = ffmpeg::ensure_ffmpeg();
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([960.0, 660.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        "RecKit",
        native_options,
        Box::new(|cc| Ok(Box::new(app_ui::RecKitApp::new(cc)))),
    ) {
        eprintln!("GUI error: {e}");
        std::process::exit(1);
    }
}
