//! Visual recording aids and global hotkeys:
//! - Showclick (expanding click rings) & Cursor Halo drawn onto captured BGRA frames
//! - Floating Magnifier loupe window following the mouse cursor
//! - On-screen floating Countdown overlay (3, 2, 1)
//! - Global Win32 Hotkeys (Ctrl+Shift+F10 Start/Stop, F11 Pause/Continue, F12 Snapshot)

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::capture::Frame;
use crate::settings::{MagnifierShape, Settings};

#[derive(Clone, Copy, Debug)]
pub struct ClickEvent {
    pub x: i32,
    pub y: i32,
    pub at: Instant,
    pub right_button: bool,
}

/// Background mouse-click tracker used by Showclick during recording.
pub struct ClickTracker {
    events: Arc<Mutex<Vec<ClickEvent>>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl ClickTracker {
    pub fn start() -> Self {
        let events = Arc::new(Mutex::new(Vec::<ClickEvent>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let ev_clone = events.clone();
        let stop_clone = stop.clone();

        let join = thread::spawn(move || {
            #[cfg(windows)]
            {
                use windows::Win32::Foundation::POINT;
                use windows::Win32::UI::Input::KeyboardAndMouse::{
                    GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON,
                };
                use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

                let mut prev_left = false;
                let mut prev_right = false;
                while !stop_clone.load(Ordering::Relaxed) {
                    unsafe {
                        let left = (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0;
                        let right = (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0;
                        if (left && !prev_left) || (right && !prev_right) {
                            let mut pt = POINT::default();
                            if GetCursorPos(&mut pt).is_ok() {
                                if let Ok(mut list) = ev_clone.lock() {
                                    if left && !prev_left {
                                        list.push(ClickEvent {
                                            x: pt.x,
                                            y: pt.y,
                                            at: Instant::now(),
                                            right_button: false,
                                        });
                                    }
                                    if right && !prev_right {
                                        list.push(ClickEvent {
                                            x: pt.x,
                                            y: pt.y,
                                            at: Instant::now(),
                                            right_button: true,
                                        });
                                    }
                                    if list.len() > 32 {
                                        let drain = list.len() - 32;
                                        list.drain(0..drain);
                                    }
                                }
                            }
                        }
                        prev_left = left;
                        prev_right = right;
                    }
                    thread::sleep(Duration::from_millis(16));
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (ev_clone, stop_clone);
            }
        });

        Self {
            events,
            stop,
            join: Some(join),
        }
    }

    pub fn recent(&self, max_age: Duration) -> Vec<ClickEvent> {
        let now = Instant::now();
        if let Ok(mut list) = self.events.lock() {
            list.retain(|e| now.duration_since(e.at) <= max_age);
            list.clone()
        } else {
            Vec::new()
        }
    }
}

impl Drop for ClickTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn current_cursor_pos() -> Option<(i32, i32)> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            return Some((pt.x, pt.y));
        }
    }
    None
}

/// Alpha-blend a filled circle or ring onto a BGRA `Frame`.
pub fn blend_circle_bgra(
    frame: &mut Frame,
    cx: i32,
    cy: i32,
    radius: i32,
    ring_thickness: Option<i32>,
    rgb: (u8, u8, u8),
    alpha: f32,
) {
    if radius <= 0 || alpha <= 0.0 {
        return;
    }
    let w = frame.width as i32;
    let h = frame.height as i32;
    let x0 = (cx - radius).max(0);
    let x1 = (cx + radius).min(w - 1);
    let y0 = (cy - radius).max(0);
    let y1 = (cy + radius).min(h - 1);
    let r2 = radius * radius;
    let inner_r2 = ring_thickness
        .map(|t| {
            let ir = (radius - t).max(0);
            ir * ir
        })
        .unwrap_or(-1);
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;

    for y in y0..=y1 {
        let dy = y - cy;
        let dy2 = dy * dy;
        let row_off = (y as usize) * (frame.width as usize) * 4;
        for x in x0..=x1 {
            let dx = x - cx;
            let d2 = dx * dx + dy2;
            if d2 <= r2 && d2 >= inner_r2 {
                let idx = row_off + (x as usize) * 4;
                frame.bgra[idx] = (frame.bgra[idx] as f32 * inv + rgb.2 as f32 * a) as u8;
                frame.bgra[idx + 1] = (frame.bgra[idx + 1] as f32 * inv + rgb.1 as f32 * a) as u8;
                frame.bgra[idx + 2] = (frame.bgra[idx + 2] as f32 * inv + rgb.0 as f32 * a) as u8;
            }
        }
    }
}

/// Draw Cursor Halo and Showclick rings onto a captured BGRA frame.
pub fn apply_cursor_effects(
    frame: &mut Frame,
    capture_x: i32,
    capture_y: i32,
    settings: &Settings,
    clicks: Option<&ClickTracker>,
) {
    if settings.showclick_halo {
        if let Some((mx, my)) = current_cursor_pos() {
            let radius = (settings.halo_diameter as i32 / 2).max(8);
            let alpha = (settings.halo_opacity as f32 / 100.0).clamp(0.05, 0.85);
            // Warm yellow-gold halo around the cursor
            blend_circle_bgra(frame, mx - capture_x, my - capture_y, radius, None, (255, 215, 0), alpha);
        }
    }

    if settings.showclick_on {
        if let Some(tracker) = clicks {
            let max_age = Duration::from_secs(settings.showclick_circle_showtime.max(1) as u64);
            let base_r = (settings.showclick_circle_size as i32 / 2).max(10);
            let base_alpha = (settings.showclick_circle_opacity as f32 / 100.0).clamp(0.1, 1.0);
            let now = Instant::now();
            for ev in tracker.recent(max_age) {
                let frac = (now.duration_since(ev.at).as_secs_f32() / max_age.as_secs_f32()).clamp(0.0, 1.0);
                let r = ((base_r as f32) * (0.5 + 0.9 * frac)) as i32;
                let a = base_alpha * (1.0 - frac);
                let color = if ev.right_button { (229, 57, 53) } else { (61, 174, 233) };
                blend_circle_bgra(frame, ev.x - capture_x, ev.y - capture_y, r, Some(4), color, a);
            }
        }
    }
}

/// Real floating Magnifier loupe window following the cursor.
#[derive(Clone, Copy)]
struct MagConfig {
    enabled: bool,
    size: u32,
    zoom: u32,
    shape: MagnifierShape,
}

pub struct MagnifierHandle {
    cfg: Arc<Mutex<MagConfig>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl MagnifierHandle {
    pub fn new() -> Self {
        let cfg = Arc::new(Mutex::new(MagConfig {
            enabled: false,
            size: 220,
            zoom: 2,
            shape: MagnifierShape::Circle,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let c2 = cfg.clone();
        let s2 = stop.clone();

        let join = thread::spawn(move || {
            #[cfg(windows)]
            run_magnifier_window(c2, s2);
            #[cfg(not(windows))]
            {
                let _ = (c2, s2);
            }
        });

        Self {
            cfg,
            stop,
            join: Some(join),
        }
    }

    pub fn update(&self, enabled: bool, size: u32, zoom: u32, shape: MagnifierShape) {
        if let Ok(mut c) = self.cfg.lock() {
            c.enabled = enabled;
            c.size = size.clamp(120, 420);
            c.zoom = zoom.clamp(2, 4);
            c.shape = shape;
        }
    }
}

impl Drop for MagnifierHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
fn run_magnifier_window(cfg: Arc<Mutex<MagConfig>>, stop: Arc<AtomicBool>) {
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, POINT};
    use windows::Win32::Graphics::Gdi::{
        CreateEllipticRgn, CreatePen, CreateRectRgn, DeleteObject, Ellipse, GetDC, GetStockObject,
        Rectangle, ReleaseDC, SelectObject, SetStretchBltMode, SetWindowRgn, StretchBlt,
        HALFTONE, NULL_BRUSH, PS_SOLID, SRCCOPY,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos,
        PeekMessageW, RegisterClassW, SetWindowPos, ShowWindow, TranslateMessage, HWND_TOPMOST,
        MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WNDCLASSW, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = w!("RecKitMagnifierClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(def_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            cls,
            w!("RecKit Magnifier"),
            WS_POPUP,
            100,
            100,
            220,
            220,
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };

        let mut msg = MSG::default();
        let mut was_enabled = false;
        let mut last_size = 0u32;
        let mut last_shape = MagnifierShape::Circle;

        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let cur = cfg.lock().map(|c| *c).unwrap_or(MagConfig {
                enabled: false,
                size: 220,
                zoom: 2,
                shape: MagnifierShape::Circle,
            });

            if !cur.enabled {
                if was_enabled {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    was_enabled = false;
                }
                thread::sleep(Duration::from_millis(40));
                continue;
            }

            let w = cur.size as i32;
            let h = if cur.shape == MagnifierShape::Ellipse {
                (cur.size * 3 / 4) as i32
            } else {
                cur.size as i32
            };

            if !was_enabled || cur.size != last_size || cur.shape != last_shape {
                let rgn = match cur.shape {
                    MagnifierShape::Rectangle => CreateRectRgn(0, 0, w, h),
                    MagnifierShape::Circle | MagnifierShape::Ellipse => CreateEllipticRgn(0, 0, w, h),
                };
                SetWindowRgn(hwnd, Some(rgn), true);
                last_size = cur.size;
                last_shape = cur.shape;
                was_enabled = true;
            }

            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok() {
                // Place loupe offset from cursor so it doesn't cover what it magnifies.
                let wx = pt.x + 28;
                let wy = pt.y + 28;
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    wx,
                    wy,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );

                let screen_dc = GetDC(None);
                let win_dc = GetDC(Some(hwnd));
                if !screen_dc.is_invalid() && !win_dc.is_invalid() {
                    SetStretchBltMode(win_dc, HALFTONE);
                    let src_w = (w / cur.zoom.max(2) as i32).max(16);
                    let src_h = (h / cur.zoom.max(2) as i32).max(16);
                    let _ = StretchBlt(
                        win_dc,
                        0,
                        0,
                        w,
                        h,
                        Some(screen_dc),
                        pt.x - src_w / 2,
                        pt.y - src_h / 2,
                        src_w,
                        src_h,
                        SRCCOPY,
                    );
                    // Crisp accent border around loupe
                    let pen = CreatePen(PS_SOLID, 3, COLORREF(0x00E9AE3D));
                    let old_p = SelectObject(win_dc, pen.into());
                    let old_b = SelectObject(win_dc, GetStockObject(NULL_BRUSH));
                    match cur.shape {
                        MagnifierShape::Rectangle => {
                            let _ = Rectangle(win_dc, 1, 1, w - 1, h - 1);
                        }
                        MagnifierShape::Circle | MagnifierShape::Ellipse => {
                            let _ = Ellipse(win_dc, 1, 1, w - 1, h - 1);
                        }
                    }
                    SelectObject(win_dc, old_b);
                    SelectObject(win_dc, old_p);
                    let _ = DeleteObject(pen.into());
                }
                if !win_dc.is_invalid() {
                    ReleaseDC(Some(hwnd), win_dc);
                }
                if !screen_dc.is_invalid() {
                    ReleaseDC(None, screen_dc);
                }
            }
            thread::sleep(Duration::from_millis(33));
        }

        let _ = DestroyWindow(hwnd);
    }
}

/// On-screen floating Countdown overlay (3, 2, 1).
pub struct CountdownOverlayHandle {
    digit: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl CountdownOverlayHandle {
    pub fn new() -> Self {
        let digit = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let d2 = digit.clone();
        let s2 = stop.clone();

        let join = thread::spawn(move || {
            #[cfg(windows)]
            run_countdown_window(d2, s2);
            #[cfg(not(windows))]
            {
                let _ = (d2, s2);
            }
        });

        Self {
            digit,
            stop,
            join: Some(join),
        }
    }

    pub fn set_digit(&self, n: u32) {
        self.digit.store(n, Ordering::Relaxed);
    }
}

impl Drop for CountdownOverlayHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
fn run_countdown_window(digit: Arc<AtomicU32>, stop: Arc<AtomicBool>) {
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::{
        CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, FillRect, GetDC, ReleaseDC,
        SelectObject, SetBkMode, SetTextColor, DT_CENTER, DT_SINGLELINE, DT_VCENTER, HGDIOBJ,
        TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
        PeekMessageW, RegisterClassW, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
        TranslateMessage, HWND_TOPMOST, LWA_COLORKEY, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN,
        SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const KEY: COLORREF = COLORREF(0x00FF00FF);

    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = w!("RecKitCountdownClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(def_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let size = 220;
        let cx = (GetSystemMetrics(SM_CXSCREEN) - size) / 2;
        let cy = (GetSystemMetrics(SM_CYSCREEN) - size) / 2;

        let hwnd = match CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            cls,
            w!("RecKit Countdown"),
            WS_POPUP,
            cx,
            cy,
            size,
            size,
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        let _ = SetLayeredWindowAttributes(hwnd, KEY, 0, LWA_COLORKEY);

        let mut last = 0u32;
        let mut msg = MSG::default();

        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let cur = digit.load(Ordering::Relaxed);
            if cur != last {
                last = cur;
                if cur == 0 {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        cx,
                        cy,
                        size,
                        size,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let dc = GetDC(Some(hwnd));
                    if !dc.is_invalid() {
                        let rc = RECT { left: 0, top: 0, right: size, bottom: size };
                        let key_b = CreateSolidBrush(KEY);
                        FillRect(dc, &rc, key_b);
                        let _ = DeleteObject(key_b.into());

                        let font = CreateFontW(180, 0, 0, 0, 800, 0, 0, 0, windows::Win32::Graphics::Gdi::FONT_CHARSET(1), windows::Win32::Graphics::Gdi::FONT_OUTPUT_PRECISION(0), windows::Win32::Graphics::Gdi::FONT_CLIP_PRECISION(0), windows::Win32::Graphics::Gdi::FONT_QUALITY(0), 0, w!("Segoe UI"));
                        let old_f = SelectObject(dc, HGDIOBJ(font.0));
                        SetBkMode(dc, TRANSPARENT);
                        let mut text: Vec<u16> = cur.to_string().encode_utf16().collect();
                        // Dark shadow
                        let mut shadow_rc = RECT { left: 5, top: 5, right: size + 5, bottom: size + 5 };
                        SetTextColor(dc, COLORREF(0x00101010));
                        DrawTextW(dc, &mut text, &mut shadow_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                        // Bright accent digit
                        let mut fg_rc = rc;
                        SetTextColor(dc, COLORREF(0x00E9AE3D));
                        DrawTextW(dc, &mut text, &mut fg_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                        SelectObject(dc, old_f);
                        let _ = DeleteObject(font.into());
                        ReleaseDC(Some(hwnd), dc);
                    }
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = DestroyWindow(hwnd);
    }
}

/// Global Win32 hotkey actions (work even when minimized or in another app).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    StartStop,
    PauseContinue,
    Snapshot,
}

pub struct GlobalHotkeyHandle {
    rx: Receiver<HotkeyAction>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
    pub registered: bool,
}

impl GlobalHotkeyHandle {
    pub fn start() -> Self {
        let (tx, rx) = channel::<HotkeyAction>();
        let (ok_tx, ok_rx) = channel::<bool>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();

        let join = thread::spawn(move || {
            #[cfg(windows)]
            {
                use windows::Win32::UI::Input::KeyboardAndMouse::{
                    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_CONTROL,
                    MOD_NOREPEAT, MOD_SHIFT, VK_F10, VK_F11, VK_F12,
                };
                use windows::Win32::UI::WindowsAndMessaging::{
                    PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY,
                };

                const ID_START_STOP: i32 = 1001;
                const ID_PAUSE: i32 = 1002;
                const ID_SNAPSHOT: i32 = 1003;

                unsafe {
                    let mods = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
                    let r1 = RegisterHotKey(None, ID_START_STOP, mods, VK_F10.0 as u32).is_ok();
                    let r2 = RegisterHotKey(None, ID_PAUSE, mods, VK_F11.0 as u32).is_ok();
                    let r3 = RegisterHotKey(None, ID_SNAPSHOT, mods, VK_F12.0 as u32).is_ok();
                    let _ = ok_tx.send(r1 && r2 && r3);

                    let mut msg = MSG::default();
                    while !stop2.load(Ordering::Relaxed) {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            if msg.message == WM_HOTKEY {
                                match msg.wParam.0 as i32 {
                                    ID_START_STOP => { let _ = tx.send(HotkeyAction::StartStop); }
                                    ID_PAUSE => { let _ = tx.send(HotkeyAction::PauseContinue); }
                                    ID_SNAPSHOT => { let _ = tx.send(HotkeyAction::Snapshot); }
                                    _ => {}
                                }
                            }
                        }
                        thread::sleep(Duration::from_millis(25));
                    }

                    let _ = UnregisterHotKey(None, ID_START_STOP);
                    let _ = UnregisterHotKey(None, ID_PAUSE);
                    let _ = UnregisterHotKey(None, ID_SNAPSHOT);
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (tx, stop2);
                let _ = ok_tx.send(false);
            }
        });

        let registered = ok_rx.recv_timeout(Duration::from_secs(1)).unwrap_or(false);
        Self {
            rx,
            stop,
            join: Some(join),
            registered,
        }
    }

    pub fn drain(&self) -> Vec<HotkeyAction> {
        let mut out = Vec::new();
        while let Ok(a) = self.rx.try_recv() {
            out.push(a);
        }
        out
    }
}

impl Drop for GlobalHotkeyHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_circle_modifies_center_pixel() {
        let mut f = Frame {
            width: 32,
            height: 32,
            bgra: vec![0; 32 * 32 * 4],
        };
        blend_circle_bgra(&mut f, 16, 16, 6, None, (255, 200, 0), 0.5);
        let idx = (16 * 32 + 16) * 4;
        assert!(f.bgra[idx + 2] > 100); // R
        assert!(f.bgra[idx + 1] > 80);  // G
    }
}

#[cfg(windows)]
unsafe extern "system" fn def_wnd_proc(hwnd: windows::Win32::Foundation::HWND, msg: u32, wparam: windows::Win32::Foundation::WPARAM, lparam: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam) }
