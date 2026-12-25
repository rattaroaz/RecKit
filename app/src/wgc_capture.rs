//! Windows Graphics Capture for a single HWND.
//!
//! Used for Window mode so occluded windows still produce their own pixels.
//! Any init/device failure is reported to the caller, which falls back to GDI.

#![cfg(windows)]

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::core::{factory, Interface};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use crate::capture::Frame;
use crate::capture_backend::copy_pitched_bgra;

pub struct WgcSession {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    _item: GraphicsCaptureItem,
    staging: Option<ID3D11Texture2D>,
    last: Option<Frame>,
}

impl WgcSession {
    pub fn open(hwnd_raw: isize) -> Result<Self, String> {
        unsafe { open_inner(hwnd_raw) }
    }

    pub fn capture(&mut self, timeout: Duration) -> Result<Frame, String> {
        unsafe { self.capture_inner(timeout) }
    }

    unsafe fn capture_inner(&mut self, timeout: Duration) -> Result<Frame, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    let _ = frame.ContentSize();
                    let surface = frame.Surface().map_err(|e| format!("Surface: {e}"))?;
                    let access: IDirect3DDxgiInterfaceAccess = surface
                        .cast()
                        .map_err(|e| format!("IDirect3DDxgiInterfaceAccess: {e}"))?;
                    let tex: ID3D11Texture2D = access
                        .GetInterface()
                        .map_err(|e| format!("GetInterface texture: {e}"))?;
                    let captured = self.copy_texture(&tex)?;
                    self.last = Some(captured.clone());
                    let _ = frame.Close();
                    return Ok(captured);
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        return self
                            .last
                            .clone()
                            .ok_or_else(|| "WGC produced no frame".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
        }
    }

    unsafe fn copy_texture(&mut self, tex: &ID3D11Texture2D) -> Result<Frame, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        let width = desc.Width.max(1);
        let height = desc.Height.max(1);
        let need_new = match self.staging.as_ref() {
            Some(st) => {
                let mut sd = D3D11_TEXTURE2D_DESC::default();
                st.GetDesc(&mut sd);
                sd.Width != desc.Width || sd.Height != desc.Height
            }
            None => true,
        };
        if need_new {
            let mut sd = desc;
            sd.Usage = D3D11_USAGE_STAGING;
            sd.BindFlags = 0;
            sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            sd.MiscFlags = 0;
            sd.MipLevels = 1;
            sd.ArraySize = 1;
            let mut st = None;
            self.device
                .CreateTexture2D(&sd, None, Some(&mut st))
                .map_err(|e| format!("WGC staging: {e}"))?;
            self.staging = st;
        }
        let staging = self.staging.as_ref().ok_or_else(|| "WGC staging missing".to_string())?;
        self.ctx.CopyResource(staging, tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("WGC Map: {e}"))?;
        let pitch = mapped.RowPitch as usize;
        let bytes = pitch.saturating_mul(height as usize);
        let slice = std::slice::from_raw_parts(mapped.pData as *const u8, bytes);
        let packed = copy_pitched_bgra(slice, pitch, width, height);
        self.ctx.Unmap(staging, 0);
        let bgra = packed.ok_or_else(|| "WGC pack failed".to_string())?;
        Ok(Frame { width, height, bgra })
    }
}

impl Drop for WgcSession {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

unsafe fn open_inner(hwnd_raw: isize) -> Result<WgcSession, String> {
    if hwnd_raw == 0 {
        return Err("invalid HWND".into());
    }
    let _ = RoInitialize(RO_INIT_MULTITHREADED);
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return Err("Windows Graphics Capture is not supported".into());
    }

    let mut device = None;
    let mut ctx = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        Default::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut ctx),
    )
    .map_err(|e| format!("WGC D3D11CreateDevice: {e}"))?;
    let device = device.ok_or_else(|| "WGC no D3D11 device".to_string())?;
    let ctx = ctx.ok_or_else(|| "WGC no D3D11 context".to_string())?;

    let dxgi: IDXGIDevice = device
        .cast()
        .map_err(|e| format!("IDXGIDevice: {e}"))?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
        .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
    let d3d_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|e| format!("IDirect3DDevice: {e}"))?;

    let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| format!("IGraphicsCaptureItemInterop: {e}"))?;
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let item: GraphicsCaptureItem = interop
        .CreateForWindow(hwnd)
        .map_err(|e| format!("CreateForWindow: {e}"))?;
    let size = item.Size().map_err(|e| format!("item.Size: {e}"))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err("WGC window size is empty".into());
    }
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &d3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(|e| format!("CreateFreeThreaded: {e}"))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| format!("CreateCaptureSession: {e}"))?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    session
        .StartCapture()
        .map_err(|e| format!("StartCapture: {e}"))?;

    Ok(WgcSession {
        device,
        ctx,
        pool,
        session,
        _item: item,
        staging: None,
        last: None,
    })
}

pub fn wgc_available() -> bool {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
        GraphicsCaptureSession::IsSupported().unwrap_or(false)
    }
}
