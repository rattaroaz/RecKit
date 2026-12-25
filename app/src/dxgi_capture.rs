//! DXGI Desktop Duplication capture (Windows).
//!
//! Creates a D3D11 device, duplicates a monitor output, copies frames through a
//! staging texture, and returns tightly packed BGRA. Device loss
//! (`DXGI_ERROR_ACCESS_LOST`) is reported so the caller can recreate or fall
//! back to GDI.

#![cfg(windows)]

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::capture::Frame;
use crate::capture_backend::{copy_pitched_bgra, crop_bgra};

pub struct DxgiDuplicator {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    last: Option<Frame>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug)]
pub enum DxgiError {
    AccessLost,
    Failed(String),
}

impl DxgiDuplicator {
    pub fn open_for_monitor(x: i32, y: i32, width: i32, height: i32) -> Result<Self, DxgiError> {
        unsafe { open_for_monitor_inner(x, y, width, height) }
    }

    pub fn capture(&mut self, timeout_ms: u32) -> Result<Frame, DxgiError> {
        unsafe { self.capture_inner(timeout_ms) }
    }

    unsafe fn capture_inner(&mut self, timeout_ms: u32) -> Result<Frame, DxgiError> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res: Option<IDXGIResource> = None;
        match self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut desktop_res) {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                return self
                    .last
                    .clone()
                    .ok_or_else(|| DxgiError::Failed("DXGI timeout with no previous frame".into()));
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Err(DxgiError::AccessLost),
            Err(e) => return Err(DxgiError::Failed(format!("AcquireNextFrame: {e}"))),
        }

        let result = self.copy_out(desktop_res);
        let _ = self.dupl.ReleaseFrame();
        result
    }

    unsafe fn copy_out(&mut self, desktop_res: Option<IDXGIResource>) -> Result<Frame, DxgiError> {
        let res = desktop_res.ok_or_else(|| DxgiError::Failed("empty DXGI desktop resource".into()))?;
        let tex: ID3D11Texture2D = res
            .cast()
            .map_err(|e| DxgiError::Failed(format!("desktop texture cast: {e}")))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        self.width = desc.Width.max(1);
        self.height = desc.Height.max(1);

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
            sd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            let mut st = None;
            self.device
                .CreateTexture2D(&sd, None, Some(&mut st))
                .map_err(|e| DxgiError::Failed(format!("CreateTexture2D staging: {e}")))?;
            self.staging = st;
        }
        let staging = self
            .staging
            .as_ref()
            .ok_or_else(|| DxgiError::Failed("missing staging texture".into()))?;
        self.ctx.CopyResource(staging, &tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| DxgiError::Failed(format!("Map staging: {e}")))?;
        let pitch = mapped.RowPitch as usize;
        let height = self.height as usize;
        let bytes = pitch.saturating_mul(height);
        let slice = std::slice::from_raw_parts(mapped.pData as *const u8, bytes);
        let packed = copy_pitched_bgra(slice, pitch, self.width, self.height);
        self.ctx.Unmap(staging, 0);
        let bgra = packed.ok_or_else(|| DxgiError::Failed("failed to pack DXGI frame".into()))?;
        let frame = Frame {
            width: self.width,
            height: self.height,
            bgra,
        };
        self.last = Some(frame.clone());
        Ok(frame)
    }
}

unsafe fn open_for_monitor_inner(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<DxgiDuplicator, DxgiError> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()
        .map_err(|e| DxgiError::Failed(format!("CreateDXGIFactory1: {e}")))?;
    let mut a_idx = 0u32;
    while let Ok(adapter1) = factory.EnumAdapters1(a_idx) {
        let mut o_idx = 0u32;
        while let Ok(output) = adapter1.EnumOutputs(o_idx) {
            if output_matches(&output, x, y, width, height) {
                let adapter: IDXGIAdapter = adapter1
                    .cast()
                    .map_err(|e| DxgiError::Failed(format!("IDXGIAdapter cast: {e}")))?;
                return create_duplicator(&adapter, &output, x, y, width, height);
            }
            o_idx += 1;
        }
        a_idx += 1;
    }
    Err(DxgiError::Failed(format!(
        "no DXGI output for monitor at ({x},{y}) {width}x{height}"
    )))
}

unsafe fn output_matches(output: &IDXGIOutput, x: i32, y: i32, width: i32, height: i32) -> bool {
    match output.GetDesc() {
        Ok(desc) => {
            let r = desc.DesktopCoordinates;
            let ow = r.right - r.left;
            let oh = r.bottom - r.top;
            (r.left == x && r.top == y) || (ow == width && oh == height && r.left == x)
        }
        Err(_) => false,
    }
}

unsafe fn create_duplicator(
    adapter: &IDXGIAdapter,
    output: &IDXGIOutput,
    _x: i32,
    _y: i32,
    width: i32,
    height: i32,
) -> Result<DxgiDuplicator, DxgiError> {
    let mut device = None;
    let mut ctx = None;
    D3D11CreateDevice(
        adapter,
        windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
        Default::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut ctx),
    )
    .or_else(|_| {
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
    })
    .map_err(|e| DxgiError::Failed(format!("D3D11CreateDevice: {e}")))?;
    let device = device.ok_or_else(|| DxgiError::Failed("no D3D11 device".into()))?;
    let ctx = ctx.ok_or_else(|| DxgiError::Failed("no D3D11 context".into()))?;
    let output1: IDXGIOutput1 = output
        .cast()
        .map_err(|e| DxgiError::Failed(format!("IDXGIOutput1: {e}")))?;
    let dupl = output1
        .DuplicateOutput(&device)
        .map_err(|e| DxgiError::Failed(format!("DuplicateOutput: {e}")))?;
    Ok(DxgiDuplicator {
        device,
        ctx,
        dupl,
        staging: None,
        last: None,
        width: width.max(1) as u32,
        height: height.max(1) as u32,
    })
}

pub fn crop_monitor_frame(frame: &Frame, monitor_x: i32, monitor_y: i32, x: i32, y: i32, w: i32, h: i32) -> Option<Frame> {
    let cx = x - monitor_x;
    let cy = y - monitor_y;
    let (cx, cy, cw, ch) = crate::capture_backend::clamp_crop_to_frame(cx, cy, w, h, frame.width, frame.height);
    let bgra = crop_bgra(&frame.bgra, frame.width, frame.height, cx, cy, cw, ch)?;
    Some(Frame {
        width: cw,
        height: ch,
        bgra,
    })
}
