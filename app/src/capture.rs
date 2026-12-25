//! Screen capture with DXGI Desktop Duplication / Windows Graphics Capture and
//! automatic GDI BitBlt fallback.
//!
//! The capture returns a BGRA frame (`Frame { width, height, bgra }`) suitable
//! for JPEG encoding and snapshot saving.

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

static SHARED_BACKEND: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn publish_backend(backend: crate::capture_backend::CaptureBackend) {
    SHARED_BACKEND.store(backend.code(), std::sync::atomic::Ordering::SeqCst);
}

fn shared_backend() -> crate::capture_backend::CaptureBackend {
    crate::capture_backend::CaptureBackend::from_code(
        SHARED_BACKEND.load(std::sync::atomic::Ordering::SeqCst),
    )
}

/// Last backend probed or activated by any capture thread.
pub fn active_backend_label() -> String {
    let backend = shared_backend();
    if backend == crate::capture_backend::CaptureBackend::Software && cfg!(windows) {
        crate::capture_backend::CaptureBackend::Gdi.display_label().to_string()
    } else {
        backend.display_label().to_string()
    }
}

/// Probe hardware capture availability without copying screen pixels.
pub fn probe_capture_backend(window_mode: bool) -> crate::capture_backend::CaptureBackend {
    #[cfg(windows)]
    {
        let backend = probe_windows_backend(window_mode);
        publish_backend(backend);
        backend
    }
    #[cfg(not(windows))]
    {
        let _ = window_mode;
        publish_backend(crate::capture_backend::CaptureBackend::Software);
        crate::capture_backend::CaptureBackend::Software
    }
}

#[cfg(windows)]
fn probe_windows_backend(window_mode: bool) -> crate::capture_backend::CaptureBackend {
    use crate::capture_backend::{select_backend, BackendCaps, CaptureBackend};

    let dxgi = enumerate_monitors().first().is_some_and(|m| {
        crate::dxgi_capture::DxgiDuplicator::open_for_monitor(m.x, m.y, m.width, m.height).is_ok()
    });
    let wgc = crate::wgc_capture::wgc_available();
    let selected = select_backend(
        BackendCaps {
            dxgi,
            wgc,
            headless: false,
        },
        window_mode,
    );
    if selected == CaptureBackend::Dxgi && !dxgi {
        CaptureBackend::Gdi
    } else if selected == CaptureBackend::Wgc && !wgc {
        if dxgi {
            CaptureBackend::Dxgi
        } else {
            CaptureBackend::Gdi
        }
    } else {
        selected
    }
}

/// Capture a frame according to `target`. `draw_cursor` draws the mouse cursor
/// into the frame using `GetCursorInfo` + `DrawIconEx`.
pub fn capture(target: &CaptureTarget, draw_cursor: bool) -> Result<Frame, CaptureError> {
    THREAD_SESSION.with(|slot| {
        let mut session = slot.borrow_mut();
        if session.is_none() {
            *session = Some(CaptureSession::new());
        }
        session.as_mut().unwrap().capture(target, draw_cursor)
    })
}

thread_local! {
    static THREAD_SESSION: std::cell::RefCell<Option<CaptureSession>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
static BACKEND_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Reusable capture session so DXGI/WGC devices stay alive across frames.
pub struct CaptureSession {
    backend: crate::capture_backend::CaptureBackend,
    #[cfg(windows)]
    dxgi: Option<crate::dxgi_capture::DxgiDuplicator>,
    #[cfg(windows)]
    dxgi_key: Option<(i32, i32, i32, i32)>,
    #[cfg(windows)]
    wgc: Option<crate::wgc_capture::WgcSession>,
    #[cfg(windows)]
    wgc_hwnd: Option<isize>,
}

impl CaptureSession {
    pub fn new() -> Self {
        Self {
            backend: if cfg!(windows) {
                crate::capture_backend::CaptureBackend::Gdi
            } else {
                crate::capture_backend::CaptureBackend::Software
            },
            #[cfg(windows)]
            dxgi: None,
            #[cfg(windows)]
            dxgi_key: None,
            #[cfg(windows)]
            wgc: None,
            #[cfg(windows)]
            wgc_hwnd: None,
        }
    }

    pub fn backend_label(&self) -> &'static str {
        self.backend.display_label()
    }

    fn set_backend(&mut self, backend: crate::capture_backend::CaptureBackend) {
        self.backend = backend;
        publish_backend(backend);
    }

    pub fn capture(&mut self, target: &CaptureTarget, draw_cursor: bool) -> Result<Frame, CaptureError> {
        #[cfg(windows)]
        {
            self.capture_windows(target, draw_cursor)
        }
        #[cfg(not(windows))]
        {
            self.set_backend(crate::capture_backend::CaptureBackend::Software);
            let _ = draw_cursor;
            software_frame(target)
        }
    }

    #[cfg(windows)]
    fn capture_windows(&mut self, target: &CaptureTarget, draw_cursor: bool) -> Result<Frame, CaptureError> {
        use crate::capture_backend::{
            area_spans_monitors, select_backend, BackendCaps, CaptureBackend, RectI,
        };

        let monitors = enumerate_monitors();
        let monitor_rects: Vec<RectI> = monitors
            .iter()
            .map(|m| RectI {
                x: m.x,
                y: m.y,
                w: m.width,
                h: m.height,
            })
            .collect();

        match target {
            CaptureTarget::Window(hwnd_opt) => {
                let hwnd = hwnd_opt.or_else(|| enumerate_windows().first().map(|w| w.hwnd));
                let caps = BackendCaps {
                    dxgi: false,
                    wgc: crate::wgc_capture::wgc_available(),
                    headless: false,
                };
                if select_backend(caps, true) == CaptureBackend::Wgc {
                    if let Some(hwnd) = hwnd {
                        if self.try_wgc(hwnd).is_ok() {
                            if let Some(session) = self.wgc.as_mut() {
                                match session.capture(std::time::Duration::from_millis(40)) {
                                    Ok(mut frame) => {
                                        self.set_backend(CaptureBackend::Wgc);
                                        if draw_cursor {
                                            if let Some((x, y, _, _)) = window_rect(hwnd) {
                                                overlay_cursor(&mut frame, x, y);
                                            }
                                        }
                                        return Ok(frame);
                                    }
                                    Err(_) => {
                                        self.wgc = None;
                                        self.wgc_hwnd = None;
                                    }
                                }
                            }
                        }
                    }
                }
                self.set_backend(crate::capture_backend::fallback_after_failure(
                    CaptureBackend::Wgc,
                    crate::capture_backend::HardwareFailure::Unavailable,
                ));
                capture_gdi_window(hwnd, draw_cursor)
            }
            CaptureTarget::Fullscreen(_) | CaptureTarget::Area { .. } => {
                let (sx, sy, sw, sh) = resolve_target_rect(target)?;
                let area = RectI { x: sx, y: sy, w: sw, h: sh };
                if matches!(target, CaptureTarget::Area { .. }) && area_spans_monitors(area, &monitor_rects) {
                    self.set_backend(CaptureBackend::Gdi);
                    let mut frame = capture_gdi(target, draw_cursor)?;
                    let _ = &mut frame;
                    return Ok(frame);
                }
                let monitor = monitors
                    .iter()
                    .find(|m| {
                        RectI {
                            x: m.x,
                            y: m.y,
                            w: m.width,
                            h: m.height,
                        }
                        .contains_rect(area)
                            || (sx >= m.x && sy >= m.y && sx < m.x + m.width && sy < m.y + m.height)
                    })
                    .or_else(|| monitors.first());
                if let Some(mon) = monitor {
                    match self.try_dxgi(mon) {
                        Ok(()) => {
                            if let Some(dup) = self.dxgi.as_mut() {
                                match dup.capture(40) {
                                    Ok(full) => {
                                        let cropped = if matches!(target, CaptureTarget::Fullscreen(_))
                                            && sx == mon.x
                                            && sy == mon.y
                                            && sw == mon.width
                                            && sh == mon.height
                                        {
                                            full
                                        } else {
                                            crate::dxgi_capture::crop_monitor_frame(
                                                &full, mon.x, mon.y, sx, sy, sw, sh,
                                            )
                                            .unwrap_or(full)
                                        };
                                        let mut frame = cropped;
                                        self.set_backend(CaptureBackend::Dxgi);
                                        if draw_cursor {
                                            overlay_cursor(&mut frame, sx, sy);
                                        }
                                        return Ok(frame);
                                    }
                                    Err(crate::dxgi_capture::DxgiError::AccessLost) => {
                                        self.dxgi = None;
                                        self.dxgi_key = None;
                                        if self.try_dxgi(mon).is_ok() {
                                            if let Some(dup) = self.dxgi.as_mut() {
                                                if let Ok(full) = dup.capture(80) {
                                                    let mut frame = crate::dxgi_capture::crop_monitor_frame(
                                                        &full, mon.x, mon.y, sx, sy, sw, sh,
                                                    )
                                                    .unwrap_or(full);
                                                    self.set_backend(CaptureBackend::Dxgi);
                                                    if draw_cursor {
                                                        overlay_cursor(&mut frame, sx, sy);
                                                    }
                                                    return Ok(frame);
                                                }
                                            }
                                        }
                                    }
                                    Err(crate::dxgi_capture::DxgiError::Failed(_)) => {
                                        self.dxgi = None;
                                        self.dxgi_key = None;
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            self.dxgi = None;
                            self.dxgi_key = None;
                        }
                    }
                }
                self.set_backend(crate::capture_backend::fallback_after_failure(
                    CaptureBackend::Dxgi,
                    crate::capture_backend::HardwareFailure::AccessLost,
                ));
                capture_gdi(target, draw_cursor)
            }
        }
    }

    #[cfg(windows)]
    fn try_dxgi(&mut self, mon: &MonitorInfo) -> Result<(), String> {
        let key = (mon.x, mon.y, mon.width, mon.height);
        if self.dxgi.is_some() && self.dxgi_key == Some(key) {
            return Ok(());
        }
        let dup = crate::dxgi_capture::DxgiDuplicator::open_for_monitor(mon.x, mon.y, mon.width, mon.height)
            .map_err(|e| match e {
                crate::dxgi_capture::DxgiError::AccessLost => "DXGI_ERROR_ACCESS_LOST".to_string(),
                crate::dxgi_capture::DxgiError::Failed(msg) => msg,
            })?;
        self.dxgi = Some(dup);
        self.dxgi_key = Some(key);
        Ok(())
    }

    #[cfg(windows)]
    fn try_wgc(&mut self, hwnd: isize) -> Result<(), String> {
        if self.wgc.is_some() && self.wgc_hwnd == Some(hwnd) {
            return Ok(());
        }
        let session = crate::wgc_capture::WgcSession::open(hwnd)?;
        self.wgc = Some(session);
        self.wgc_hwnd = Some(hwnd);
        Ok(())
    }
}

impl Default for CaptureSession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(windows))]
fn software_frame(target: &CaptureTarget) -> Result<Frame, CaptureError> {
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

#[cfg(windows)]
fn overlay_cursor(frame: &mut Frame, origin_x: i32, origin_y: i32) {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, DI_NORMAL, ICONINFO,
    };

    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: frame.width as i32,
                biHeight: -(frame.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return;
            }
        };
        if bits.is_null() {
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return;
        }
        std::ptr::copy_nonoverlapping(frame.bgra.as_ptr(), bits as *mut u8, frame.bgra.len());
        let old = SelectObject(mem_dc, bitmap.into());
        let mut ci = CURSORINFO::default();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci).is_ok() && !ci.hCursor.0.is_null() {
            let mut ii = ICONINFO::default();
            if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
                let cx = ci.ptScreenPos.x - origin_x - ii.xHotspot as i32;
                let cy = ci.ptScreenPos.y - origin_y - ii.yHotspot as i32;
                let _ = DrawIconEx(mem_dc, cx, cy, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL);
                if !ii.hbmMask.is_invalid() {
                    let _ = DeleteObject(ii.hbmMask.into());
                }
                if !ii.hbmColor.is_invalid() {
                    let _ = DeleteObject(ii.hbmColor.into());
                }
            }
        }
        std::ptr::copy_nonoverlapping(bits as *const u8, frame.bgra.as_mut_ptr(), frame.bgra.len());
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
}

#[cfg(windows)]
fn capture_gdi_window(hwnd: Option<isize>, draw_cursor: bool) -> Result<Frame, CaptureError> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
        ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
    use windows::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, DI_NORMAL, ICONINFO,
    };

    let hwnd_raw = hwnd.ok_or_else(|| CaptureError("no visible window found".to_string()))?;
    let (sx, sy, sw, sh) = window_rect(hwnd_raw)
        .ok_or_else(|| CaptureError("selected window is closed or minimized".to_string()))?;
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
        let hwnd = HWND(hwnd_raw as *mut c_void);
        const PW_RENDERFULLCONTENT: u32 = 2;
        let printed = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        if !printed {
            SelectObject(mem_dc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return capture_gdi(&CaptureTarget::Area { x: sx, y: sy, w: sw, h: sh }, draw_cursor);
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
        bi.bmiHeader.biHeight = -sh;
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
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        if lines == 0 {
            return capture_gdi(&CaptureTarget::Area { x: sx, y: sy, w: sw, h: sh }, draw_cursor);
        }
        Ok(Frame { width, height, bgra })
    }
}

#[cfg(windows)]
fn capture_gdi(target: &CaptureTarget, draw_cursor: bool) -> Result<Frame, CaptureError> {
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

    #[test]
    fn capture_session_reports_backend_and_gdi_fallback_on_headless() {
        let _guard = BACKEND_TEST_LOCK.lock().unwrap();
        let mut session = CaptureSession::new();
        let frame = session
            .capture(&CaptureTarget::Area { x: 0, y: 0, w: 32, h: 16 }, false)
            .expect("session capture");
        assert_eq!(frame.width, 32);
        assert_eq!(frame.height, 16);
        let label = session.backend_label();
        assert!(
            label == "DXGI Desktop Duplication"
                || label == "Windows Graphics Capture (WGC)"
                || label == "GDI fallback"
                || label == "software",
            "unexpected backend {label}"
        );
        #[cfg(not(windows))]
        assert_eq!(session.backend_label(), "software");
        assert_eq!(active_backend_label(), label);
    }

    #[test]
    fn capture_backend_report_is_visible_across_threads() {
        let _guard = BACKEND_TEST_LOCK.lock().unwrap();
        publish_backend(crate::capture_backend::CaptureBackend::Gdi);
        assert_eq!(active_backend_label(), "GDI fallback");
        let worker = std::thread::spawn(|| {
            publish_backend(crate::capture_backend::CaptureBackend::Dxgi);
        });
        worker.join().expect("worker");
        assert_eq!(active_backend_label(), "DXGI Desktop Duplication");
        let worker = std::thread::spawn(|| {
            publish_backend(crate::capture_backend::CaptureBackend::Wgc);
        });
        worker.join().expect("worker");
        assert_eq!(active_backend_label(), "Windows Graphics Capture (WGC)");
        let probed = probe_capture_backend(false);
        assert_eq!(active_backend_label(), probed.display_label());
    }
}
