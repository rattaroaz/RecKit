//! Capture backend selection, region cropping, and device-loss fallback policy.
//!
//! Hardware capture (DXGI Desktop Duplication / Windows Graphics Capture) is
//! preferred. GDI BitBlt is the automatic fallback when the GPU path is missing,
//! loses the device/session, or cannot cover the requested target.

/// Active screen-capture backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureBackend {
    Dxgi,
    Wgc,
    Gdi,
    Software,
}

impl CaptureBackend {
    /// Human-readable label for the Log tab and recording diagnostics.
    pub fn display_label(self) -> &'static str {
        match self {
            CaptureBackend::Dxgi => "DXGI Desktop Duplication",
            CaptureBackend::Wgc => "Windows Graphics Capture (WGC)",
            CaptureBackend::Gdi => "GDI fallback",
            CaptureBackend::Software => "software",
        }
    }

    pub fn from_code(code: u8) -> Self {
        match code {
            1 => CaptureBackend::Dxgi,
            2 => CaptureBackend::Wgc,
            3 => CaptureBackend::Gdi,
            _ => CaptureBackend::Software,
        }
    }

    pub fn code(self) -> u8 {
        match self {
            CaptureBackend::Software => 0,
            CaptureBackend::Dxgi => 1,
            CaptureBackend::Wgc => 2,
            CaptureBackend::Gdi => 3,
        }
    }
}

/// Why a hardware backend should yield to GDI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareFailure {
    Unavailable,
    AccessLost,
}

/// Inputs that decide which backend to try first.
#[derive(Clone, Copy, Debug)]
pub struct BackendCaps {
    pub dxgi: bool,
    pub wgc: bool,
    pub headless: bool,
}

/// Choose the preferred backend for a capture kind.
pub fn select_backend(caps: BackendCaps, window_target: bool) -> CaptureBackend {
    if caps.headless || (!caps.dxgi && !caps.wgc) {
        return CaptureBackend::Gdi;
    }
    if window_target {
        if caps.wgc {
            CaptureBackend::Wgc
        } else if caps.dxgi {
            CaptureBackend::Dxgi
        } else {
            CaptureBackend::Gdi
        }
    } else if caps.dxgi {
        CaptureBackend::Dxgi
    } else if caps.wgc {
        CaptureBackend::Wgc
    } else {
        CaptureBackend::Gdi
    }
}

/// After a hardware failure, always fall back to GDI so recording continues.
pub fn fallback_after_failure(current: CaptureBackend, _reason: HardwareFailure) -> CaptureBackend {
    match current {
        CaptureBackend::Gdi | CaptureBackend::Software => current,
        CaptureBackend::Dxgi | CaptureBackend::Wgc => CaptureBackend::Gdi,
    }
}

/// Inclusive-exclusive rectangle in virtual-screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RectI {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl RectI {
    pub fn right(self) -> i32 {
        self.x.saturating_add(self.w)
    }
    pub fn bottom(self) -> i32 {
        self.y.saturating_add(self.h)
    }

    pub fn contains_rect(self, other: RectI) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
            && other.w > 0
            && other.h > 0
    }
}

/// Crop `area` out of a monitor frame. Returns None if the rectangles do not overlap.
pub fn crop_region(monitor: RectI, area: RectI) -> Option<RectI> {
    let x0 = area.x.max(monitor.x);
    let y0 = area.y.max(monitor.y);
    let x1 = area.right().min(monitor.right());
    let y1 = area.bottom().min(monitor.bottom());
    let w = x1 - x0;
    let h = y1 - y0;
    if w <= 0 || h <= 0 {
        None
    } else {
        Some(RectI { x: x0, y: y0, w, h })
    }
}

/// True when `area` spans more than one of `monitors`.
pub fn area_spans_monitors(area: RectI, monitors: &[RectI]) -> bool {
    monitors.iter().filter(|m| crop_region(**m, area).is_some()).count() > 1
}

/// Clamp a crop so it stays inside a `width x height` frame.
pub fn clamp_crop_to_frame(crop_x: i32, crop_y: i32, crop_w: i32, crop_h: i32, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let fw = width as i32;
    let fh = height as i32;
    let x = crop_x.clamp(0, fw.saturating_sub(1).max(0));
    let y = crop_y.clamp(0, fh.saturating_sub(1).max(0));
    let w = crop_w.max(1).min(fw - x).max(1) as u32;
    let h = crop_h.max(1).min(fh - y).max(1) as u32;
    (x as u32, y as u32, w, h)
}

/// Copy a BGRA sub-rectangle out of a tightly packed frame.
pub fn crop_bgra(src: &[u8], src_w: u32, src_h: u32, x: u32, y: u32, w: u32, h: u32) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || x + w > src_w || y + h > src_h {
        return None;
    }
    let expected = (src_w as usize).checked_mul(src_h as usize)?.checked_mul(4)?;
    if src.len() < expected {
        return None;
    }
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for row in 0..h as usize {
        let src_off = ((y as usize + row) * src_w as usize + x as usize) * 4;
        let dst_off = row * w as usize * 4;
        let n = w as usize * 4;
        out[dst_off..dst_off + n].copy_from_slice(&src[src_off..src_off + n]);
    }
    Some(out)
}

/// Copy from a mapped texture that may have a larger row pitch than `width * 4`.
pub fn copy_pitched_bgra(src: &[u8], pitch: usize, width: u32, height: u32) -> Option<Vec<u8>> {
    let row_bytes = (width as usize).checked_mul(4)?;
    if pitch < row_bytes {
        return None;
    }
    let needed = pitch.checked_mul(height as usize)?;
    if src.len() < needed && pitch != row_bytes {
        // Allow tightly packed buffers shorter only if pitch matches.
    }
    if src.len() < row_bytes.checked_mul(height as usize)? {
        return None;
    }
    if pitch == row_bytes && src.len() >= row_bytes * height as usize {
        return Some(src[..row_bytes * height as usize].to_vec());
    }
    if src.len() < needed {
        return None;
    }
    let mut out = vec![0u8; row_bytes * height as usize];
    for y in 0..height as usize {
        let s = y * pitch;
        let d = y * row_bytes;
        out[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_selection_prefers_hardware_and_falls_back_on_headless() {
        let gpu = BackendCaps { dxgi: true, wgc: true, headless: false };
        assert_eq!(select_backend(gpu, false), CaptureBackend::Dxgi);
        assert_eq!(select_backend(gpu, true), CaptureBackend::Wgc);

        let no_wgc = BackendCaps { dxgi: true, wgc: false, headless: false };
        assert_eq!(select_backend(no_wgc, true), CaptureBackend::Dxgi);

        let headless = BackendCaps { dxgi: true, wgc: true, headless: true };
        assert_eq!(select_backend(headless, false), CaptureBackend::Gdi);

        let none = BackendCaps { dxgi: false, wgc: false, headless: false };
        assert_eq!(select_backend(none, false), CaptureBackend::Gdi);
        assert_eq!(CaptureBackend::Dxgi.display_label(), "DXGI Desktop Duplication");
        assert_eq!(CaptureBackend::Wgc.display_label(), "Windows Graphics Capture (WGC)");
        assert_eq!(CaptureBackend::from_code(CaptureBackend::Dxgi.code()), CaptureBackend::Dxgi);
        assert_eq!(CaptureBackend::Gdi.display_label(), "GDI fallback");
    }

    #[test]
    fn device_loss_falls_back_to_gdi() {
        assert_eq!(
            fallback_after_failure(CaptureBackend::Dxgi, HardwareFailure::AccessLost),
            CaptureBackend::Gdi
        );
        assert_eq!(
            fallback_after_failure(CaptureBackend::Wgc, HardwareFailure::Unavailable),
            CaptureBackend::Gdi
        );
        assert_eq!(
            fallback_after_failure(CaptureBackend::Gdi, HardwareFailure::AccessLost),
            CaptureBackend::Gdi
        );
    }

    #[test]
    fn region_crop_and_clamp_stay_inside_the_monitor() {
        let mon = RectI { x: 1920, y: 0, w: 1920, h: 1080 };
        let area = RectI { x: 2000, y: 100, w: 640, h: 360 };
        let crop = crop_region(mon, area).expect("overlap");
        assert_eq!(crop, area);
        assert!(mon.contains_rect(area));

        let overflow = RectI { x: 3700, y: 1000, w: 400, h: 200 };
        let clipped = crop_region(mon, overflow).expect("partial");
        assert_eq!(clipped, RectI { x: 3700, y: 1000, w: 140, h: 80 });

        let (x, y, w, h) = clamp_crop_to_frame(-10, -4, 80, 40, 64, 32);
        assert_eq!((x, y, w, h), (0, 0, 64, 32));
    }

    #[test]
    fn area_across_monitors_is_detected() {
        let left = RectI { x: 0, y: 0, w: 1920, h: 1080 };
        let right = RectI { x: 1920, y: 0, w: 1920, h: 1080 };
        let span = RectI { x: 1800, y: 100, w: 400, h: 200 };
        assert!(area_spans_monitors(span, &[left, right]));
        let inside = RectI { x: 100, y: 100, w: 400, h: 200 };
        assert!(!area_spans_monitors(inside, &[left, right]));
    }

    #[test]
    fn crop_bgra_extracts_subrectangle() {
        let mut src = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let i = (y * 4 + x) * 4;
                src[i] = x as u8;
                src[i + 1] = y as u8;
                src[i + 2] = 7;
                src[i + 3] = 255;
            }
        }
        let crop = crop_bgra(&src, 4, 4, 1, 1, 2, 2).unwrap();
        assert_eq!(crop.len(), 2 * 2 * 4);
        assert_eq!(&crop[0..4], &[1, 1, 7, 255]);
        assert_eq!(&crop[4..8], &[2, 1, 7, 255]);
        assert!(crop_bgra(&src, 4, 4, 3, 3, 2, 2).is_none());
    }

    #[test]
    fn pitched_copy_strips_row_padding() {
        let width = 2u32;
        let height = 2u32;
        let pitch = 16usize;
        let mut src = vec![0u8; pitch * height as usize];
        src[0..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        src[16..24].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        let packed = copy_pitched_bgra(&src, pitch, width, height).unwrap();
        assert_eq!(packed, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    }
}
