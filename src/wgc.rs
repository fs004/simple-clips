//! Windows Graphics Capture: the desktop compositor hands us finished pictures of a screen. Costs a game that draws hundreds
//! of frames a second far less than Desktop Duplication, which makes Windows copy every one of them.
use crate::common::*;
use crate::log;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::*;

/// The compositor copies the screen only while it has an empty buffer. We hand back exactly one per frame of ours, so however
/// fast a game draws, it costs that many copies and no more. One is being read, two are on their way: that smooths out small
/// differences in timing.
const BUFFERS: i32 = 3;
const SESSION: &str = "Windows.Graphics.Capture.GraphicsCaptureSession";
fn has(property: &str) -> bool { ApiInformation::IsPropertyPresent(&w(SESSION), &w(property)).unwrap_or(false) }

/// What this needs exists since Windows 11 (capture without a coloured border around the screen).
fn supported() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        unsafe { _ = CoIncrementMTAUsage() }; // the capture classes are kept, so COM has to stay up between captures
        GraphicsCaptureSession::IsSupported().unwrap_or(false) && has("IsBorderRequired") && has("IsCursorCaptureEnabled")
            && GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless).and_then(|a| a.join()).is_ok_and(|s| s == AppCapabilityAccessStatus::Allowed)
    })
}

struct Running { dev: IDirect3DDevice, _item: GraphicsCaptureItem, pool: Direct3D11CaptureFramePool, ses: GraphicsCaptureSession, frame: Option<Direct3D11CaptureFrame>, tex: Option<ID3D11Texture2D>, size: SizeInt32, fmt: DirectXPixelFormat, closed: Arc<AtomicBool>, cursor: bool }
impl Running {
    fn new(dev: &ID3D11Device, m: HMONITOR, hdr: bool, cursor: bool) -> Result<Self> { unsafe {
        let dev: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>()?)?.cast()?;
        let item: GraphicsCaptureItem = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForMonitor(m)?;
        let closed = Arc::new(AtomicBool::new(false));
        let c = closed.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| { c.store(true, Relaxed); Ok(()) }))?;
        let fmt = if hdr { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized };
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&dev, fmt, BUFFERS, size)?;
        let ses = pool.CreateCaptureSession(&item)?;
        let r = Self { dev, _item: item, pool, ses, frame: None, tex: None, size, fmt, closed, cursor };
        r.ses.SetIsBorderRequired(false)?;
        r.ses.SetIsCursorCaptureEnabled(cursor)?;
        // Every picture, please. The default is a hidden limit of 60 a second, and any limit drops frames of games that run close to it.
        if has("MinUpdateInterval") { r.ses.SetMinUpdateInterval(windows_time::TimeSpan::from_micros(100))? }
        r.ses.StartCapture()?;
        Ok(r)
    } }
    fn latest(&mut self) -> Result<bool> { unsafe {
        let n = match self.pool.TryGetNextFrame() { Ok(n) => n, Err(e) if e.code().is_ok() => return Ok(false), Err(e) => return Err(e) };
        let s = n.ContentSize()?;
        if s != self.size { // the resolution changed: new buffers, the next picture has the right size
            self.tex = None;
            n.Close()?;
            if let Some(f) = self.frame.take() { f.Close()? }
            self.size = s;
            self.pool.Recreate(&self.dev, self.fmt, BUFFERS, s)?;
            return Ok(false);
        }
        self.tex = Some(n.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?);
        if let Some(f) = self.frame.replace(n) { f.Close()? }
        Ok(true)
    } }
}
impl Drop for Running { fn drop(&mut self) { self.tex = None; if let Some(f) = self.frame.take() { _ = f.Close() } _ = self.ses.Close(); _ = self.pool.Close(); } }

#[derive(Default)]
pub struct ScreenCapture(Option<Running>);
impl ScreenCapture {
    /// False: not available here.
    pub fn start(&mut self, dev: &ID3D11Device, m: HMONITOR, hdr: bool, cursor: bool) -> bool {
        self.stop();
        if !supported() { return false }
        match Running::new(dev, m, hdr, cursor) { Ok(r) => { self.0 = Some(r); true } Err(e) => { log!("video: graphics capture {}", Hr(&e)); false } }
    }
    pub fn stop(&mut self) { self.0 = None }
    pub fn running(&self) -> bool { self.0.is_some() }
    /// The screen went away.
    pub fn closed(&self) -> bool { self.0.as_ref().is_some_and(|r| r.closed.load(Relaxed)) }
    pub fn cursor(&mut self, on: bool) { if let Some(r) = &mut self.0 && r.cursor != on { r.cursor = on; _ = r.ses.SetIsCursorCaptureEnabled(on) } }
    /// True: there is a newer picture; `texture()` stays valid until the next one or `stop()`.
    pub fn latest(&mut self) -> bool {
        let Some(r) = &mut self.0 else { return false };
        r.latest().unwrap_or_else(|e| { log!("video: graphics capture lost {}", Hr(&e)); r.closed.store(true, Relaxed); false })
    }
    pub fn texture(&self) -> Option<&ID3D11Texture2D> { self.0.as_ref()?.tex.as_ref() }
}
