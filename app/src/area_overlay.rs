//! Interactive on-screen Area Selection overlay (QvkRegionChoise equivalent),
//! click-and-drag region drawer, and click-to-pick window selector (Windows).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::settings::clamp_area_rect;

const BORDER_PX: i32 = 10;
const TOP_BAR_PX: i32 = 26;

#[derive(Clone, Debug)]
struct OverlayState {
    visible: bool,
    recording: bool,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    ui_version: u64,
    overlay_version: u64,
}

/// Handle to the persistent on-screen Area Selection frame window.
pub struct AreaOverlayHandle {
    state: Arc<Mutex<OverlayState>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl AreaOverlayHandle {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        let (cx, cy, cw, ch) = clamp_area_rect(x, y, w, h);
        let state = Arc::new(Mutex::new(OverlayState {
            visible: false,
            recording: false,
            x: cx,
            y: cy,
            w: cw,
            h: ch,
            ui_version: 1,
            overlay_version: 0,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let st_clone = state.clone();
        let stop_clone = stop.clone();

        let join = thread::spawn(move || {
            #[cfg(windows)]
            run_area_overlay_window(st_clone, stop_clone);
            #[cfg(not(windows))]
            {
                let _ = (st_clone, stop_clone);
            }
        });

        Self {
            state,
            stop,
            join: Some(join),
        }
    }

    pub fn set_visible(&self, visible: bool) {
        if let Ok(mut s) = self.state.lock() {
            if s.visible != visible {
                s.visible = visible;
                s.ui_version += 1;
            }
        }
    }

    pub fn is_visible(&self) -> bool {
        self.state.lock().map(|s| s.visible).unwrap_or(false)
    }

    pub fn set_recording(&self, recording: bool) {
        if let Ok(mut s) = self.state.lock() {
            if s.recording != recording {
                s.recording = recording;
                s.ui_version += 1;
            }
        }
    }

    /// Push updated rect from the main UI to the on-screen overlay.
    pub fn set_rect_from_ui(&self, x: i32, y: i32, w: i32, h: i32) {
        let (cx, cy, cw, ch) = clamp_area_rect(x, y, w, h);
        if let Ok(mut s) = self.state.lock() {
            if s.x != cx || s.y != cy || s.w != cw || s.h != ch {
                s.x = cx;
                s.y = cy;
                s.w = cw;
                s.h = ch;
                s.ui_version += 1;
            }
        }
    }

    /// Poll if the user moved/resized the on-screen overlay; returns `Some((x, y, w, h))` when changed.
    pub fn poll_rect_from_overlay(&self, last_seen: &mut u64) -> Option<(i32, i32, i32, i32)> {
        if let Ok(s) = self.state.lock() {
            if s.overlay_version != *last_seen {
                *last_seen = s.overlay_version;
                return Some((s.x, s.y, s.w, s.h));
            }
        }
        None
    }
}

impl Drop for AreaOverlayHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
fn run_area_overlay_window(state: Arc<Mutex<OverlayState>>, stop: Arc<AtomicBool>) {
    use std::ffi::c_void;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
        InvalidateRect, SelectObject, SetBkMode, SetTextColor, DT_CENTER, DT_SINGLELINE,
        DT_VCENTER, HGDIOBJ, PAINTSTRUCT, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowLongPtrW,
        GetWindowRect, LoadCursorW, PeekMessageW, RegisterClassW, SetLayeredWindowAttributes,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
        GWLP_USERDATA, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT,
        HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_TOPMOST, IDC_ARROW, LWA_COLORKEY, MSG,
        PM_REMOVE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND,
        WM_EXITSIZEMOVE, WM_MOVE, WM_NCHITTEST, WM_PAINT, WM_SIZE, WNDCLASSW, WS_EX_LAYERED,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    const KEY_COLOR: COLORREF = COLORREF(0x00FF00FF); // Magenta chroma-key (transparent + click-through)
    const GREEN_BORDER: COLORREF = COLORREF(0x0059BD2E); // #2EBD59 (BGR)
    const RED_BORDER: COLORREF = COLORREF(0x003539E5); // #E53935 (BGR)
    const HANDLE_COLOR: COLORREF = COLORREF(0x00FFFFFF);
    const BAR_BG: COLORREF = COLORREF(0x00242424);

    struct WndCtx {
        state: Arc<Mutex<OverlayState>>,
        applying_from_ui: bool,
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WndCtx;
        match msg {
            WM_ERASEBKGND => return LRESULT(1),
            WM_NCHITTEST => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let mut rc = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rc);
                let lx = x - rc.left;
                let ly = y - rc.top;
                let w = rc.right - rc.left;
                let h = rc.bottom - rc.top;
                let edge = BORDER_PX + 4;

                let left = lx < edge;
                let right = lx >= w - edge;
                let top = ly < edge;
                let bottom = ly >= h - edge;

                if top && left { return LRESULT(HTTOPLEFT as isize); }
                if top && right { return LRESULT(HTTOPRIGHT as isize); }
                if bottom && left { return LRESULT(HTBOTTOMLEFT as isize); }
                if bottom && right { return LRESULT(HTBOTTOMRIGHT as isize); }
                if left { return LRESULT(HTLEFT as isize); }
                if right { return LRESULT(HTRIGHT as isize); }
                if top { return LRESULT(HTTOP as isize); }
                if bottom { return LRESULT(HTBOTTOM as isize); }
                if ly < TOP_BAR_PX {
                    return LRESULT(HTCAPTION as isize);
                }
                return LRESULT(HTCLIENT as isize);
            }
            WM_MOVE | WM_SIZE | WM_EXITSIZEMOVE => {
                if !ptr.is_null() {
                    let ctx = &mut *ptr;
                    if !ctx.applying_from_ui {
                        let mut rc = RECT::default();
                        if GetWindowRect(hwnd, &mut rc).is_ok() {
                            let inner_x = rc.left + BORDER_PX;
                            let inner_y = rc.top + TOP_BAR_PX;
                            let inner_w = (rc.right - rc.left) - BORDER_PX * 2;
                            let inner_h = (rc.bottom - rc.top) - TOP_BAR_PX - BORDER_PX;
                            let (cx, cy, cw, ch) = clamp_area_rect(inner_x, inner_y, inner_w, inner_h);
                            if let Ok(mut s) = ctx.state.lock() {
                                if s.x != cx || s.y != cy || s.w != cw || s.h != ch {
                                    s.x = cx;
                                    s.y = cy;
                                    s.w = cw;
                                    s.h = ch;
                                    s.overlay_version += 1;
                                }
                            }
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rc);
                let w = rc.right - rc.left;
                let h = rc.bottom - rc.top;

                let (recording, ax, ay, aw, ah) = if !ptr.is_null() {
                    let ctx = &*ptr;
                    ctx.state
                        .lock()
                        .map(|s| (s.recording, s.x, s.y, s.w, s.h))
                        .unwrap_or((false, 0, 0, 640, 480))
                } else {
                    (false, 0, 0, 640, 480)
                };

                // 1) Fill entire window with chroma-key magenta (transparent + click-through)
                let key_brush = CreateSolidBrush(KEY_COLOR);
                let full_rc = RECT { left: 0, top: 0, right: w, bottom: h };
                FillRect(hdc, &full_rc, key_brush);
                let _ = DeleteObject(key_brush.into());

                // 2) Outer border frame (drawn strictly OUTSIDE the capture interior!)
                let border_brush = CreateSolidBrush(if recording { RED_BORDER } else { GREEN_BORDER });
                let top_bar_rc = RECT { left: 0, top: 0, right: w, bottom: TOP_BAR_PX };
                let left_rc = RECT { left: 0, top: TOP_BAR_PX, right: BORDER_PX, bottom: h };
                let right_rc = RECT { left: w - BORDER_PX, top: TOP_BAR_PX, right: w, bottom: h };
                let bottom_rc = RECT { left: 0, top: h - BORDER_PX, right: w, bottom: h };
                FillRect(hdc, &top_bar_rc, border_brush);
                FillRect(hdc, &left_rc, border_brush);
                FillRect(hdc, &right_rc, border_brush);
                FillRect(hdc, &bottom_rc, border_brush);
                let _ = DeleteObject(border_brush.into());

                // 3) Dark label pill in top drag bar
                let bar_bg_brush = CreateSolidBrush(BAR_BG);
                let pill_rc = RECT { left: BORDER_PX, top: 2, right: (w - BORDER_PX).max(BORDER_PX + 10), bottom: TOP_BAR_PX - 2 };
                FillRect(hdc, &pill_rc, bar_bg_brush);
                let _ = DeleteObject(bar_bg_brush.into());

                // 4) White corner resize markers
                let handle_brush = CreateSolidBrush(HANDLE_COLOR);
                let hs = 8;
                let corners = [
                    RECT { left: 1, top: 1, right: 1 + hs, bottom: 1 + hs },
                    RECT { left: w - 1 - hs, top: 1, right: w - 1, bottom: 1 + hs },
                    RECT { left: 1, top: h - 1 - hs, right: 1 + hs, bottom: h - 1 },
                    RECT { left: w - 1 - hs, top: h - 1 - hs, right: w - 1, bottom: h - 1 },
                ];
                for c in corners {
                    FillRect(hdc, &c, handle_brush);
                }
                let _ = DeleteObject(handle_brush.into());

                // 5) Crisp badge text
                let font = CreateFontW(
                    15, 0, 0, 0, 600, 0, 0, 0, windows::Win32::Graphics::Gdi::FONT_CHARSET(1), windows::Win32::Graphics::Gdi::FONT_OUTPUT_PRECISION(0), windows::Win32::Graphics::Gdi::FONT_CLIP_PRECISION(0), windows::Win32::Graphics::Gdi::FONT_QUALITY(0), 0,
                    w!("Segoe UI"),
                );
                let old_font = SelectObject(hdc, HGDIOBJ(font.0));
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x00FFFFFF));
                let badge = if recording {
                    format!("REC  {}x{} @ ({}, {})", aw, ah, ax, ay)
                } else {
                    format!("Area: {}x{} @ ({}, {})  |  Drag bar to move, edges to resize", aw, ah, ax, ay)
                };
                let mut wide: Vec<u16> = badge.encode_utf16().collect();
                let mut text_rc = pill_rc;
                DrawTextW(hdc, &mut wide, &mut text_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                SelectObject(hdc, old_font);
                let _ = DeleteObject(font.into());

                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("RecKitAreaOverlayClass");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name,
            w!("RecKit Area"),
            WS_POPUP,
            100,
            100,
            660,
            516,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };

        let ctx = Box::new(WndCtx {
            state: state.clone(),
            applying_from_ui: false,
        });
        let ctx_ptr = Box::into_raw(ctx);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
        let _ = SetLayeredWindowAttributes(hwnd, KEY_COLOR, 0, LWA_COLORKEY);

        let mut last_ui_version = 0u64;
        let mut msg = MSG::default();

        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let snap = state.lock().ok().map(|s| s.clone());
            if let Some(s) = snap {
                if s.ui_version != last_ui_version {
                    last_ui_version = s.ui_version;
                    let ctx_ref = &mut *ctx_ptr;
                    ctx_ref.applying_from_ui = true;
                    let wx = s.x - BORDER_PX;
                    let wy = s.y - TOP_BAR_PX;
                    let ww = s.w + BORDER_PX * 2;
                    let wh = s.h + TOP_BAR_PX + BORDER_PX;
                    if s.visible {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            wx,
                            wy,
                            ww,
                            wh,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    } else {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    ctx_ref.applying_from_ui = false;
                }
            }

            thread::sleep(std::time::Duration::from_millis(16));
        }

        let _ = DestroyWindow(hwnd);
        let _ = Box::from_raw(ctx_ptr);
        let _ = POINT::default();
        let _ = PCWSTR::null();
        let _ = std::ptr::null::<c_void>();
    }
}

/// Interactive click-and-drag full-virtual-screen region drawer (Escape or right-click cancels).
pub fn draw_region_interactive() -> Option<(i32, i32, i32, i32)> {
    #[cfg(windows)]
    {
        use windows::core::w;
        use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
        use windows::Win32::Graphics::Gdi::{
            BeginPaint, CreatePen, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
            InvalidateRect, Rectangle, SelectObject, GetStockObject, NULL_BRUSH, PAINTSTRUCT,
            PS_SOLID,
        };
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
            GetSystemMetrics, GetWindowLongPtrW, LoadCursorW, PeekMessageW, RegisterClassW,
            SetLayeredWindowAttributes, SetWindowLongPtrW, ShowWindow, TranslateMessage,
            CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, IDC_CROSS, LWA_ALPHA, MSG,
            PM_REMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN, SW_SHOW, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
            WM_PAINT, WM_RBUTTONDOWN, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP,
        };

        struct DragCtx {
            vx: i32,
            vy: i32,
            dragging: bool,
            start: POINT,
            cur: POINT,
            done: bool,
            result: Option<(i32, i32, i32, i32)>,
        }

        unsafe extern "system" fn proc_fn(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DragCtx;
            if ptr.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let ctx = &mut *ptr;
            match msg {
                WM_LBUTTONDOWN => {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    ctx.dragging = true;
                    ctx.start = pt;
                    ctx.cur = pt;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                WM_MOUSEMOVE => {
                    if ctx.dragging {
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        ctx.cur = pt;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    return LRESULT(0);
                }
                WM_LBUTTONUP => {
                    if ctx.dragging {
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        let x0 = ctx.start.x.min(pt.x);
                        let y0 = ctx.start.y.min(pt.y);
                        let w = (ctx.start.x - pt.x).abs();
                        let h = (ctx.start.y - pt.y).abs();
                        if w >= 16 && h >= 16 {
                            ctx.result = Some(clamp_area_rect(x0, y0, w, h));
                        }
                        ctx.done = true;
                    }
                    return LRESULT(0);
                }
                WM_RBUTTONDOWN | WM_KEYDOWN => {
                    if msg == WM_RBUTTONDOWN || wparam.0 == VK_ESCAPE.0 as usize {
                        ctx.done = true;
                        return LRESULT(0);
                    }
                }
                WM_PAINT => {
                    let mut ps = PAINTSTRUCT::default();
                    let hdc = BeginPaint(hwnd, &mut ps);
                    let bg = CreateSolidBrush(COLORREF(0x00101010));
                    FillRect(hdc, &ps.rcPaint, bg);
                    let _ = DeleteObject(bg.into());

                    if ctx.dragging {
                        let x0 = ctx.start.x.min(ctx.cur.x) - ctx.vx;
                        let y0 = ctx.start.y.min(ctx.cur.y) - ctx.vy;
                        let x1 = ctx.start.x.max(ctx.cur.x) - ctx.vx;
                        let y1 = ctx.start.y.max(ctx.cur.y) - ctx.vy;
                        let pen = CreatePen(PS_SOLID, 3, COLORREF(0x0059BD2E));
                        let old_pen = SelectObject(hdc, pen.into());
                        let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
                        let _ = Rectangle(hdc, x0, y0, x1, y1);
                        SelectObject(hdc, old_brush);
                        SelectObject(hdc, old_pen);
                        let _ = DeleteObject(pen.into());
                    }
                    let _ = EndPaint(hwnd, &ps);
                    return LRESULT(0);
                }
                _ => {}
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1920);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1080);

            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = w!("RecKitDrawRegionClass");
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(proc_fn),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
                lpszClassName: cls,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                cls,
                w!("Draw Capture Region"),
                WS_POPUP,
                vx,
                vy,
                vw,
                vh,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;

            let ctx = Box::new(DragCtx {
                vx,
                vy,
                dragging: false,
                start: POINT::default(),
                cur: POINT::default(),
                done: false,
                result: None,
            });
            let ptr = Box::into_raw(ctx);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 85, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOW);

            let mut msg = MSG::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !(*ptr).done && std::time::Instant::now() < deadline {
                if (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0 {
                    break;
                }
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            let res = (*ptr).result;
            let _ = DestroyWindow(hwnd);
            let _ = Box::from_raw(ptr);
            let _ = RECT::default();
            let _ = HWND_TOPMOST;
            res
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Wait for the user's next left-click on any non-RecKit window and return its root HWND.
pub fn pick_window_interactive() -> Option<isize> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetAncestor, GetCursorPos, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
        };

        unsafe {
            let self_pid = GetCurrentProcessId();
            // Wait for current click (on the Pick Window button) to release.
            let wait_release = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0
                && std::time::Instant::now() < wait_release
            {
                thread::sleep(std::time::Duration::from_millis(15));
            }

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while std::time::Instant::now() < deadline {
                if (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0 {
                    return None;
                }
                if (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_ok() {
                        let raw = WindowFromPoint(pt);
                        if !raw.0.is_null() {
                            let root = GetAncestor(raw, GA_ROOT);
                            let target = if !root.0.is_null() { root } else { raw };
                            let mut pid = 0u32;
                            GetWindowThreadProcessId(target, Some(&mut pid));
                            if pid != self_pid && pid != 0 {
                                return Some(target.0 as isize);
                            }
                        }
                    }
                }
                thread::sleep(std::time::Duration::from_millis(20));
            }
            None
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}
