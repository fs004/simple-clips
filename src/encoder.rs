//! The GPU's own video encoder, through Media Foundation.
use crate::common::*;
use crate::gpu::*;
use crate::image::variant_u32;
use crate::log;
use crate::settings::*;
use std::collections::{HashMap, VecDeque};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicI32, Ordering::SeqCst};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::*;

/// A frame the encoder can read, as brightness and colour planes to draw into.
pub type Frame = (IMFSample, ID3D11RenderTargetView, ID3D11RenderTargetView);
struct Planes { _tex: ID3D11Texture2D, y: ID3D11RenderTargetView, uv: ID3D11RenderTargetView }
pub struct Encoder {
    pub codec: i32, fps: i32, dev: ID3D11Device, mgr: IMFDXGIDeviceManager, mft: IMFTransform, events: IMFMediaEventGenerator, alloc: IMFVideoSampleAllocatorEx, api: Option<ICodecAPI>,
    planes: HashMap<(usize, u32), Planes>, pending: VecDeque<IMFSample>, need_input: i32,
}

fn pair(a: i32, b: i32) -> u64 { (a as u64) << 32 | b as u64 }
/// Takes one finished frame out of the encoder.
fn output(mft: &IMFTransform) -> Result<Option<IMFSample>> { unsafe {
    let si = mft.GetOutputStreamInfo(0)?;
    let own = if si.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 == 0 { let s = MFCreateSample()?; s.AddBuffer(&MFCreateMemoryBuffer(si.cbSize.max(4 << 20))?)?; Some(s) } else { None };
    let (mut b, mut st) = ([MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(own), ..Default::default() }], 0);
    let r = mft.ProcessOutput(0, &mut b, &mut st);
    let [b] = b;
    drop(ManuallyDrop::into_inner(b.pEvents));
    let s = ManuallyDrop::into_inner(b.pSample);
    r.map(|_| s)
} }

impl Encoder {
    pub fn new(g: &Gpu, ad: &IDXGIAdapter1, codec: i32, w: i32, h: i32, fps: i32, mbps: i32) -> Result<Self> { unsafe {
        let sub = [MFVideoFormat_AV1, MFVideoFormat_HEVC, MFVideoFormat_H264][codec as usize];
        let (ea, luid) = (attributes_store(1)?, ad.GetDesc1()?.AdapterLuid);
        ea.SetBlob(&MFT_ENUM_ADAPTER_LUID, std::slice::from_raw_parts(&luid as *const _ as *const u8, size_of::<LUID>()))?;
        let (mut acts, mut n) = (std::ptr::null_mut::<Option<IMFActivate>>(), 0);
        MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: sub }), &ea, &mut acts, &mut n).at("MFTEnum2")?;
        let found: Vec<_> = (0..n as usize).filter_map(|i| acts.add(i).read()).collect();
        CoTaskMemFree(Some(acts as _));
        let mft: IMFTransform = found.first().ok_or(Error::from(MF_E_TOPO_CODEC_NOT_FOUND)).and_then(|a| a.ActivateObject()).at("encoder")?;
        drop(found);
        mft.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        let (mut token, mut mgr) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut mgr).at("MFCreateDXGIDeviceManager")?;
        let mgr = mgr.ok_or(E_POINTER)?;
        mgr.ResetDevice(&g.dev, token).at("ResetDevice")?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize).at("SET_D3D_MANAGER")?;

        let (bps, api) = (mbps as u32 * 1_000_000, mft.cast::<ICodecAPI>().ok());
        if let Some(a) = &api {
            for (k, v, name) in [(CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32, "rate control"), (CODECAPI_AVEncCommonMeanBitRate, bps, "bitrate"), (CODECAPI_AVEncMPVGOPSize, fps as u32, "gop")] {
                if let Err(e) = a.SetValue(&k, &variant_u32(v)) { log!("video: {name} rejected {}", Hr(&e)) }
            }
        }
        let kind = |sub: &GUID| -> Result<IMFMediaType> {
            let t = media_type()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?; t.SetGUID(&MF_MT_SUBTYPE, sub)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?; t.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?; t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            for (k, v) in [(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0), (MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0), (MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0), (MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0), (MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0)] { t.SetUINT32(&k, v as u32)? }
            Ok(t)
        };
        let ot = kind(&sub)?;
        ot.SetUINT32(&MF_MT_AVG_BITRATE, bps)?;
        ot.SetUINT32(&MF_MT_MPEG2_PROFILE, match codec { H264 => eAVEncH264VProfile_High.0, HEVC => eAVEncH265VProfile_Main_420_8.0, _ => eAVEncAV1VProfile_Main_420_8.0 } as u32)?;
        mft.SetOutputType(0, &ot, 0).at("SetOutputType")?;
        let it = kind(&MFVideoFormat_NV12)?;
        mft.SetInputType(0, &it, 0).at("SetInputType")?;

        let mut alloc: Option<IMFVideoSampleAllocatorEx> = None;
        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut alloc as *mut _ as _).at("MFCreateVideoSampleAllocatorEx")?;
        let (alloc, aa) = (alloc.ok_or(E_POINTER)?, attributes_store(2)?);
        alloc.SetDirectXManager(&mgr).at("SetDirectXManager")?;
        aa.SetUINT32(&MF_SA_D3D11_BINDFLAGS, (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32)?;
        aa.SetUINT32(&MF_SA_D3D11_USAGE, D3D11_USAGE_DEFAULT.0 as u32)?;
        alloc.InitializeSampleAllocatorEx(4, 12, &aa, &it).at("InitializeSampleAllocatorEx")?;
        let events = mft.cast()?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).at("BEGIN_STREAMING")?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).at("START_OF_STREAM")?;
        Ok(Self { codec, fps, dev: g.dev.clone(), mgr, mft, events, alloc, api, planes: HashMap::new(), pending: VecDeque::new(), need_input: 0 })
    } }

    /// None: the encoder is behind.
    pub fn next_frame(&mut self, g: &Gpu) -> Result<Option<Frame>> { unsafe {
        let Ok(s) = self.alloc.AllocateSample() else { return Ok(None) };
        if self.pending.len() >= 6 { return Ok(None) }
        let (b, mut t): (IMFDXGIBuffer, Option<ID3D11Texture2D>) = (s.GetBufferByIndex(0).at("GetBufferByIndex")?.cast()?, None);
        b.GetResource(&ID3D11Texture2D::IID, &mut t as *mut _ as _).at("GetResource")?;
        let (t, idx) = (t.ok_or(E_POINTER)?, b.GetSubresourceIndex()?);
        let k = (t.as_raw() as usize, idx);
        if !self.planes.contains_key(&k) {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            t.GetDesc(&mut d);
            let view = |f| {
                let v = if d.ArraySize > 1 { D3D11_RENDER_TARGET_VIEW_DESC { Format: f, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DARRAY, Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2DArray: D3D11_TEX2D_ARRAY_RTV { MipSlice: 0, FirstArraySlice: idx, ArraySize: 1 } } } }
                    else { D3D11_RENDER_TARGET_VIEW_DESC { Format: f, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } } } };
                made(|o| g.dev.CreateRenderTargetView(&t, Some(&v), o)).at("CreateRenderTargetView")
            };
            let (y, uv) = (view(DXGI_FORMAT_R8_UNORM)?, view(DXGI_FORMAT_R8G8_UNORM)?);
            self.planes.insert(k, Planes { _tex: t, y, uv });
        }
        let p = &self.planes[&k];
        Ok(Some((s, p.y.clone(), p.uv.clone())))
    } }
    pub fn force_key(&self) { if let Some(a) = &self.api { unsafe { _ = a.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1)) } } }
    pub fn send(&mut self, s: IMFSample, ts: i64) -> Result<()> { unsafe { s.SetSampleTime(ts)?; s.SetSampleDuration(HNS / self.fps as i64)? }; self.pending.push_back(s); Ok(()) }

    /// Feeds waiting frames in and hands finished ones (time, is a keyframe, data) to `sink`.
    pub fn pump(&mut self, mut sink: impl FnMut(i64, bool, &[u8])) -> Result<()> { unsafe {
        loop {
            while self.need_input > 0 && let Some(s) = self.pending.front() { self.mft.ProcessInput(0, s, 0).at("ProcessInput")?; self.pending.pop_front(); self.need_input -= 1 }
            let e = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) { Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()), r => r.at("GetEvent")? };
            let t = MF_EVENT_TYPE(e.GetType()? as i32);
            if t == MEError { let s = e.GetStatus()?; log!("video: encoder error 0x{:08x}", s.0); return Err(if s.is_err() { s } else { E_FAIL }.into()) }
            if t == METransformNeedInput { self.need_input += 1 }
            if t != METransformHaveOutput { continue }
            match output(&self.mft) {
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => { if let Ok(t) = self.mft.GetOutputAvailableType(0, 0) { _ = self.mft.SetOutputType(0, &t, 0) } }
                Err(e) => return Err(e).at("ProcessOutput"),
                Ok(None) => {}
                Ok(Some(s)) => {
                    let Ok(b) = s.ConvertToContiguousBuffer() else { continue };
                    let (mut p, mut n) = (std::ptr::null_mut(), 0);
                    if b.Lock(&mut p, None, Some(&mut n)).is_err() { continue }
                    sink(s.GetSampleTime().unwrap_or(0), s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0, std::slice::from_raw_parts(p, n as usize));
                    _ = b.Unlock();
                }
            }
        }
    } }
}

// ---- retiring ----------------------------------------------------------------
// NVIDIA's encoder runs queued work on threads of its own and crashes if it is shut down while some is left. So an encoder that
// is no longer needed finishes its frames and rests a moment before it goes, on a separate thread.
static RETIRING: AtomicI32 = AtomicI32::new(0);
impl Drop for Encoder {
    fn drop(&mut self) {
        self.pending.clear();
        self.api = None;
        RETIRING.fetch_add(1, SeqCst);
        let all = Any::new((self.mft.clone(), self.events.clone(), self.alloc.clone(), self.mgr.clone(), self.dev.clone()));
        std::thread::spawn(move || {
            { let _com = Com::mta(); let (mft, events, ..) = &all.take(); retire(mft, events) }
            RETIRING.fetch_sub(1, SeqCst);
        });
    }
}
fn retire(mft: &IMFTransform, events: &IMFMediaEventGenerator) { unsafe {
    let (mut done, t0) = (false, now());
    _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
    if mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).is_ok() {
        while !done && now() - t0 < 5_000_000 {
            let t = match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) { Ok(e) => MF_EVENT_TYPE(e.GetType().unwrap_or(0) as i32), Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => { sleep(2); continue } Err(_) => break };
            if t == MEError { break }
            if t == METransformDrainComplete { done = true }
            if t == METransformHaveOutput { _ = output(mft) }
        }
    }
    if !done { log!("video: the encoder didn't finish in time") }
    _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
    sleep(400);
    if let Ok(s) = mft.cast::<IMFShutdown>() { _ = s.Shutdown() }
} }
/// Before Media Foundation shuts down.
pub fn wait_for_encoders() { for _ in 0..200 { if RETIRING.load(SeqCst) == 0 { break } sleep(10) } }
