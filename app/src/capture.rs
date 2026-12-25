//! Screen capture via GDI BitBlt (Windows only).
//!
//! All `unsafe` code in the crate lives in this module. The capture returns a
//! BGRA frame (`Frame { width, height, bgra }`) suitable for JPEG encoding and
//! snapshot saving.

use std::fmt;

/// A captured screen frame in BGRA byte order, top-down rows.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// BGRA pixels, row-major, `width * height * 4` bytes.
    pub bgra: Vec<u8>,
}

impl Frame {
    /// Convert BGRA to RGB (for JPEG/PNG saving).
    pub fn to_rgb(&self) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((self.width as usize) * (self.height as usize) * 3);
        for chunk in self.bgra.chunks_exact(4) {
            rgb.push(chunk[2]); // R
            rgb.push(chunk[1]); // G
            rgb.push(chunk[0]); // B
        }
        rgb
    }
}

/// Information about one display monitor.
#[derive(Clone, Debug)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

/// Information about a visible top-level window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// What to capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureTarget {
    /// Capture the whole monitor with the given index (0 = primary).
    Fullscreen(usize),
    /// Capture a specific window by HWND (or first visible non-self window if None).
    Window(Option<isize>),
    /// Capture a rectangular area in virtual-screen coordinates.
    Area { x: i32, y: i32, w: i32, h: i32 },
}

/// Capture error type (simple string wrapper).
#[derive(Debug)]
pub struct CaptureError(pub String);

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CaptureError {}

/// Enable process DPI awareness so GDI screen coordinates match physical pixels.
pub fn enable_dpi_awareness() {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::SetProcessDPIAware;
        unsafe {
            let _ = SetProcessDPIAware();
        }
    }
}

/// Enumerate monitors via `EnumDisplayMonitors` / `GetMonitorInfoW`.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    {
        use windows::core::BOOL;
        use windows::Win32::Foundation::{LPARAM, RECT};
        use windows::Win32::Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
        };

        let mut monitors: Vec<MonitorInfo> = Vec::new();

        unsafe extern "system" fn callback(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let list = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let ok = GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _);
            if ok.as_bool() {
                let rc = info.monitorInfo.rcMonitor;
                let name = String::from_utf16_lossy(
                    &info.szDevice[..info
                        .szDevice
                        .iter()
                        .position(|c| *c == 0)
                        .unwrap_or(info.szDevice.len())],
                );
                let primary = (info.monitorInfo.dwFlags & 1) != 0; // MONITORINFOF_PRIMARY
                list.push(MonitorInfo {
                    index: list.len(),
                    name,
                    x: rc.left,
                    y: rc.top,
                    width: rc.right - rc.left,
                    height: rc.bottom - rc.top,
                    primary,
                });
            }
            BOOL(1)
        }

        let ptr = &mut monitors as *mut Vec<MonitorInfo> as usize;
        unsafe {
            let _ = EnumDisplayMonitors(None, None, Some(callback), LPARAM(ptr as isize));
        }

        // Ensure primary monitor is index 0 if enumeration order differs.
        if let Some(pos) = monitors.iter().position(|m| m.primary) {
            if pos != 0 {
                monitors.swap(0, pos);
                for (i, m) in monitors.iter_mut().enumerate() {
                    m.index = i;
                }
            }
        }
        monitors
    }
    #[cfg(not(windows))]
    {
        vec![MonitorInfo {
            index: 0,
            name: "DISPLAY1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        }]
    }
}

/// Get the visible bounds of a specific window, preferring DWM extended frame bounds
/// so Windows 11 drop-shadow margins are excluded.
pub fn window_rect(hwnd_raw: isize) -> Option<(i32, i32, i32, i32)> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow};

        if hwnd_raw == 0 {
            return None;
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
                return None;
            }
            let mut rc = RECT::default();
            let got_dwm = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rc as *mut RECT as *mut c_void,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok();
            if !got_dwm && GetWindowRect(hwnd, &mut rc).is_err() {
                return None;
            }
            let w = rc.right - rc.left;
            let h = rc.bottom - rc.top;
            if w > 0 && h > 0 {
                return Some((rc.left, rc.top, w, h));
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd_raw;
        None
    }
}

/// Enumerate visible top-level application windows, excluding this process's own windows,
/// minimized windows, tool windows, and cloaked UWP background windows.
pub fn enumerate_windows() -> Vec<WindowInfo> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use windows::core::BOOL;
        use windows::Win32::Foundation::{HWND, LPARAM};
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::WindowsAndMessaging::{
            EnumWindows, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW,
            GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
        };

        struct State {
            self_pid: u32,
            list: Vec<WindowInfo>,
        }

        let mut state = State {
            self_pid: unsafe { GetCurrentProcessId() },
            list: Vec::new(),
        };

        unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let state = &mut *(lparam.0 as *mut State);
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == state.self_pid {
                return BOOL(1);
            }
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
                return BOOL(1);
            }
            let mut cloaked: u32 = 0;
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                std::mem::size_of::<u32>() as u32,
            );
            if cloaked != 0 {
                return BOOL(1);
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return BOOL(1);
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let copied = GetWindowTextW(hwnd, &mut buf);
            if copied <= 0 {
                return BOOL(1);
            }
            let title = String::from_utf16_lossy(&buf[..copied as usize]).trim().to_string();
            if title.is_empty() || title == "Program Manager" || title.to_ascii_lowercase().contains("reckit") {
                return BOOL(1);
            }
            let hwnd_raw = hwnd.0 as isize;
            if let Some((x, y, width, height)) = window_rect(hwnd_raw) {
                if width >= 32 && height >= 32 {
                    state.list.push(WindowInfo {
                        hwnd: hwnd_raw,
                        title,
                        x,
                        y,
                        width,
                        height,
                    });
                }
            }
            BOOL(1)
        }

        let ptr = &mut state as *mut State as usize;
        unsafe {
            let _ = EnumWindows(Some(callback), LPARAM(ptr as isize));
        }
        state.list
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Rectangle of the current foreground window (in screen coordinates).
pub fn foreground_window_rect() -> Option<(i32, i32, i32, i32)> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            window_rect(hwnd.0 as isize)
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Resolve a `CaptureTarget` once into a concrete `(x, y, w, h)` screen rectangle.
pub fn resolve_target_rect(target: &CaptureTarget) -> Result<(i32, i32, i32, i32), CaptureError> {
    match target {
        CaptureTarget::Fullscreen(idx) => {
            let monitors = enumerate_monitors();
            let m = monitors
                .iter()
                .find(|m| m.index == *idx)
                .or_else(|| monitors.first())
                .ok_or_else(|| CaptureError("no monitors found".to_string()))?;
            Ok((m.x, m.y, m.width, m.height))
        }
        CaptureTarget::Window(Some(hwnd)) => window_rect(*hwnd)
            .ok_or_else(|| CaptureError("selected window is closed or minimized".to_string())),
        CaptureTarget::Window(None) => {
            if let Some(first) = enumerate_windows().into_iter().next() {
                Ok((first.x, first.y, first.width, first.height))
            } else {
                foreground_window_rect()
                    .ok_or_else(|| CaptureError("no visible window found".to_string()))
            }
        }
        CaptureTarget::Area { x, y, w, h } => {
            if *w <= 0 || *h <= 0 {
                return Err(CaptureError("capture area width and height must be positive".to_string()));
            }
            Ok((*x, *y, *w, *h))
        }
    }
}

/// Capture a frame according to `target`. `draw_cursor` draws the mouse cursor
/// into the frame using `GetCursorInfo` + `DrawIconEx`.
pub fn capture(target: &CaptureTarget, draw_cursor: bool) -> Result<Frame, CaptureError> {
    #[cfg(windows)]
    {
        capture_windows(target, draw_cursor)
    }
    #[cfg(not(windows))]
    {
        let (w, h) = match target {
            CaptureTarget::Fullscreen(_) => (640, 360),
            CaptureTarget::Window(_) => (640, 360),
            CaptureTarget::Area { w, h, .. } => ((*w).max(1) as u32, (*h).max(1) as u32),
        };
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for (i, px) in bgra.chunks_exact_mut(4).enumerate() {
            px[0] = (i % 256) as u8;
            px[1] = 128;
            px[2] = 64;
            px[3] = 255;
        }
        Ok(Frame { width: w, height: h, bgra })
    }
}

#[cfg(windows)]
fn capture_windows(target: &CaptureTarget, draw_cursor: bool) -> Result<Frame, CaptureError> {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, DI_NORMAL, ICONINFO,
    };

    let (sx, sy, sw, sh) = resolve_target_rect(target)?;
    if sw <= 0 || sh <= 0 {
        return Err(CaptureError("empty capture rectangle".to_string()));
    }
    let width = sw as u32;
    let height = sh as u32;

    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err(CaptureError("GetDC failed".to_string()));
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            return Err(CaptureError("CreateCompatibleDC failed".to_string()));
        }
        let bitmap = CreateCompatibleBitmap(screen_dc, sw, sh);
        if bitmap.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return Err(CaptureError("CreateCompatibleBitmap failed".to_string()));
        }
        let old = SelectObject(mem_dc, bitmap.into());

        let blt_ok = BitBlt(mem_dc, 0, 0, sw, sh, Some(screen_dc), sx, sy, SRCCOPY).is_ok();
        if !blt_ok {
            SelectObject(mem_dc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return Err(CaptureError("BitBlt failed".to_string()));
        }

        if draw_cursor {
            let mut ci = CURSORINFO::default();
            ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
            if GetCursorInfo(&mut ci).is_ok() && !ci.hCursor.0.is_null() {
                let mut ii = ICONINFO::default();
                if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
                    let cx = ci.ptScreenPos.x - sx - ii.xHotspot as i32;
                    let cy = ci.ptScreenPos.y - sy - ii.yHotspot as i32;
                    let _ = DrawIconEx(mem_dc, cx, cy, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL);
                    if !ii.hbmMask.is_invalid() {
                        let _ = DeleteObject(ii.hbmMask.into());
                    }
                    if !ii.hbmColor.is_invalid() {
                        let _ = DeleteObject(ii.hbmColor.into());
                    }
                }
            }
        }

        let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = sw;
        bi.bmiHeader.biHeight = -sh; // negative => top-down rows
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB.0;
        let lines = GetDIBits(
            mem_dc,
            bitmap,
            0,
            height,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
        if lines == 0 {
            SelectObject(mem_dc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return Err(CaptureError("GetDIBits failed".to_string()));
        }

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);

        Ok(Frame { width, height, bgra })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_to_rgb_swaps_channels() {
        let f = Frame {
            width: 1,
            height: 1,
            bgra: vec![10, 20, 30, 255],
        };
        assert_eq!(f.to_rgb(), vec![30, 20, 10]);
    }

    #[test]
    fn capture_area_produces_frame() {
        let f = capture(&CaptureTarget::Area { x: 0, y: 0, w: 32, h: 16 }, false)
            .expect("capture area");
        assert_eq!(f.width, 32);
        assert_eq!(f.height, 16);
        assert_eq!(f.bgra.len(), 32 * 16 * 4);
    }

    #[test]
    fn capture_area_rejects_non_positive_dimensions() {
        assert!(resolve_target_rect(&CaptureTarget::Area { x: 0, y: 0, w: 0, h: 100 }).is_err());
        assert!(resolve_target_rect(&CaptureTarget::Area { x: 0, y: 0, w: 100, h: -5 }).is_err());
    }
}
