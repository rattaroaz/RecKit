//! Snapshot saving (PNG, JPG, BMP) and optional Windows clipboard copy.

use std::fs;
use std::path::{Path, PathBuf};

use image::{ImageBuffer, RgbImage};

use crate::capture::Frame;
use crate::settings::{output_filename, DateTimeParts, SnapshotFormat};

/// Save `frame` as PNG, JPG, or BMP into `folder`, creating the folder if missing.
pub fn save_snapshot(
    frame: &Frame,
    folder: &Path,
    format: SnapshotFormat,
) -> Result<PathBuf, String> {
    fs::create_dir_all(folder).map_err(|e| format!("create snapshot folder: {}", e))?;

    let ext = format.as_str();
    let name = output_filename(&DateTimeParts::now_local(), ext);
    let path = folder.join(name);

    let rgb = frame.to_rgb();
    let img: RgbImage = ImageBuffer::from_raw(frame.width, frame.height, rgb)
        .ok_or_else(|| "frame buffer size mismatch".to_string())?;

    match format {
        SnapshotFormat::Png => img.save(&path).map_err(|e| format!("save PNG: {}", e))?,
        SnapshotFormat::Jpg => img.save(&path).map_err(|e| format!("save JPG: {}", e))?,
        SnapshotFormat::Bmp => img.save(&path).map_err(|e| format!("save BMP: {}", e))?,
    }

    Ok(path)
}

/// Copy a captured BGRA frame to the Windows clipboard as `CF_DIB`.
pub fn copy_frame_to_clipboard(frame: &Frame) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::ptr::copy_nonoverlapping;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

        const CF_DIB: u32 = 8;
        let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
        let row_bytes = (frame.width as usize) * 4;
        let pixel_bytes = row_bytes * (frame.height as usize);
        let total_size = header_size + pixel_bytes;

        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, total_size)
                .map_err(|e| format!("GlobalAlloc: {}", e))?;
            let ptr = GlobalLock(hmem) as *mut u8;
            if ptr.is_null() {
                return Err("GlobalLock returned null".to_string());
            }

            let header = BITMAPINFOHEADER {
                biSize: header_size as u32,
                biWidth: frame.width as i32,
                // Positive height => bottom-up DIB (most compatible with Windows apps).
                biHeight: frame.height as i32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: pixel_bytes as u32,
                ..Default::default()
            };
            copy_nonoverlapping(&header as *const _ as *const u8, ptr, header_size);

            // Flip top-down BGRA rows into bottom-up DIB rows.
            let dst_pixels = ptr.add(header_size);
            let h = frame.height as usize;
            for y in 0..h {
                let src_row = frame.bgra.as_ptr().add(y * row_bytes);
                let dst_row = dst_pixels.add((h - 1 - y) * row_bytes);
                copy_nonoverlapping(src_row, dst_row, row_bytes);
            }
            let _ = GlobalUnlock(hmem);

            if OpenClipboard(None).is_err() {
                return Err("OpenClipboard failed".to_string());
            }
            let _ = EmptyClipboard();
            let res = SetClipboardData(CF_DIB, Some(HANDLE(hmem.0)));
            let _ = CloseClipboard();
            if res.is_err() {
                return Err("SetClipboardData failed".to_string());
            }
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = frame;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_filename_extension() {
        let dt = DateTimeParts {
            year: 2024,
            month: 3,
            day: 7,
            hour: 9,
            minute: 5,
            second: 42,
        };
        assert_eq!(
            output_filename(&dt, SnapshotFormat::Png.as_str()),
            "RecKit-2024-03-07_09-05-42.png"
        );
        assert_eq!(
            output_filename(&dt, SnapshotFormat::Jpg.as_str()),
            "RecKit-2024-03-07_09-05-42.jpg"
        );
        assert_eq!(
            output_filename(&dt, SnapshotFormat::Bmp.as_str()),
            "RecKit-2024-03-07_09-05-42.bmp"
        );
    }

    #[test]
    fn save_snapshot_writes_file() {
        let folder = std::env::temp_dir().join(format!(
            "reckit-snap-test-{}",
            std::process::id()
        ));
        let frame = Frame {
            width: 4,
            height: 2,
            bgra: vec![255; 4 * 2 * 4],
        };
        for fmt in SnapshotFormat::all() {
            let path = save_snapshot(&frame, &folder, fmt).expect("save snapshot");
            assert!(path.exists());
            assert_eq!(path.extension().and_then(|s| s.to_str()), Some(fmt.as_str()));
        }
        let _ = fs::remove_dir_all(&folder);
    }
}
