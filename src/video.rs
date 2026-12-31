//! Graphics capture (or Desktop Duplication) -> GPU scale / cursor / NV12 -> hardware encoder MFT -> ring.
//!
//! One thread does it all, once per output frame. Nothing is injected into games. Any failure (UAC prompt, lock screen, mode
//! switch, driver reset, protected windows) is retried until it works; nothing here can turn Instant Replay off.
use crate::app;
use crate::bitstream::*;
use crate::common::*;
use crate::encoder::Encoder;
use crate::games::*;
use crate::gpu::*;
use crate::log;
use crate::mp4::REC;
use crate::ring::*;
use crate::settings::*;
use crate::wgc::ScreenCapture;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

#[derive(Clone, Copy, Default)]
pub struct ShotOptions { /** 0 = as large as the screen */ pub height: i32, pub aspect: f64, pub cursor: bool }
#[derive(Default)]
struct Shared { thumb_want: u32, thumb_have: u32, thumb: Image, shot_want: Option<ShotOptions>, shot_done: bool, shot: Image }

pub struct Video {
    thread: Mutex<Option<JoinHandle<()>>>, run: AtomicBool, m: Mutex<Shared>, cv: Condvar,
    /// Screen being captured right now
    live: AtomicIsize,
    pub frames: AtomicU64, pub dropped: AtomicU64,
    /// Ask the encoder for a keyframe: a recording starts now, not at the next one
    pub force_key: AtomicBool,
    /// Nothing to record right now: no game, or one on the skip list
    pub idle: AtomicBool,
    /// Counts changes of resolution, HDR or screens
    pub display_gen: AtomicI32,
    /// Keep showing the last picture in the video
    pub hold: AtomicBool,
}
pub static VIDEO: Video = Video::new();

/// Plain screen copy: right for a desktop where nothing moves, black for exclusive fullscreen games.
fn gdi_grab(m: HMONITOR, o: &ShotOptions) -> Option<Image> { unsafe {
    let r = monitor_info(m).rcMonitor;
    let (sw, sh) = (r.right - r.left, r.bottom - r.top);
    if sw <= 0 || sh <= 0 { return None }
    let h = if o.height != 0 { o.height } else { sh };
    let w = (h as f64 * if o.aspect != 0. { o.aspect } else { sw as f64 / sh as f64 }).round() as i32;
    let (s, mut bits, mut out) = (GetDC(None), std::ptr::null_mut(), None);
    let d = CreateCompatibleDC(Some(s));
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    if let Ok(b) = CreateDIBSection(Some(d), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
        let old = SelectObject(d, b.into());
        SetStretchBltMode(d, HALFTONE);
        let ok = StretchBlt(d, 0, 0, w, h, Some(s), r.left, r.top, sw, sh, SRCCOPY).as_bool();
        _ = GdiFlush();
        if ok && !bits.is_null() { out = Some(Image { w, h, px: std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec() }) }
        SelectObject(d, old);
        _ = DeleteObject(b.into());
    }
    _ = DeleteDC(d);
    ReleaseDC(None, s);
    out
} }

fn pointer_shape(g: &Gpu, c: HCURSOR) -> Option<Cursor> { unsafe {
    let copy = CopyIcon(HICON(c.0)).ok()?; // its owner may drop it at any time
    let mut i = ICONINFO::default();
    let ok = GetIconInfo(copy, &mut i).is_ok();
    _ = DestroyIcon(copy);
    if !ok { return None }
    let dc = GetDC(None);
    let read = |b: HBITMAP| {
        let mut d = BITMAP::default();
        if b.is_invalid() || GetObjectW(b.into(), size_of::<BITMAP>() as i32, Some(&mut d as *mut _ as _)) == 0 { return None }
        let mut bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: d.bmWidth, biHeight: -d.bmHeight, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        let mut px = vec![0u32; (d.bmWidth * d.bmHeight) as usize];
        (GetDIBits(dc, b, 0, d.bmHeight as u32, Some(px.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS) > 0).then_some((px, d.bmWidth, d.bmHeight))
    };
    let (mask, color) = (read(i.hbmMask), read(i.hbmColor));
    ReleaseDC(None, dc);
    _ = DeleteObject(i.hbmMask.into()); _ = DeleteObject(i.hbmColor.into());
    let (mask, w, mh) = mask?;
    let h = if color.is_some() { mh } else { mh / 2 }; // without colours: the mask, and what to draw below it
    let n = (w * h) as usize;
    let (mut normal, mut inv, mut has) = (vec![0u32; n], vec![0u32; n], false);
    match color {
        Some((c, cw, ch)) if (cw, ch) == (w, h) => if c.iter().any(|p| p >> 24 != 0) { normal = c } else {
            for k in 0..n { if mask[k] & 0xffffff == 0 { normal[k] = c[k] | 0xff000000 } else if c[k] & 0xffffff != 0 { inv[k] = c[k] | 0xff000000; has = true } }
        },
        Some(_) => return None,
        None => for k in 0..n { match (mask[k] & 1 != 0, mask[k + n] & 1 != 0) { (false, x) => normal[k] = if x { 0xffffffff } else { 0xff000000 }, (true, true) => { inv[k] = 0xffffffff; has = true } _ => {} } },
    }
    Some(Cursor { normal: g.texture(w, h, Some(&normal)).ok(), invert: if has { g.texture(w, h, Some(&inv)).ok() } else { None }, w, h, hot: POINT { x: i.xHotspot as i32, y: i.yHotspot as i32 }, ..Default::default() })
} }

fn find_output(m: HMONITOR) -> Result<(IDXGIAdapter1, IDXGIOutput6)> { unsafe {
    let f: IDXGIFactory1 = CreateDXGIFactory1().at("CreateDXGIFactory1")?;
    let mut i = 0;
    while let Ok(ad) = f.EnumAdapters1(i) {
        i += 1;
        let mut j = 0;
        while let Ok(o) = ad.EnumOutputs(j) { j += 1; if o.GetDesc()?.Monitor == m { return Ok((ad, o.cast()?)) } }
    }
    Err(DXGI_ERROR_NOT_FOUND.into())
} }

/// The video being made: its size, its frame, its encoder.
struct Stream { enc: Encoder, clean: Tex, comp: Tex, thumb: Tex, thumb_stage: ID3D11Texture2D, thumb_w: i32, thumb_h: i32, thumb_pending: bool, w: i32, h: i32, scratch: Vec<u8>, seq: Vec<u8>, sets: Sets, sent_private: bool }
struct Shot { stage: ID3D11Texture2D, w: i32, h: i32, age: i32 }

struct Pipeline<'a> {
    v: &'a Video, set: Arc<Settings>, cursor: bool, mon: HMONITOR, gpu: Gpu, output: IDXGIOutput6, dup: Option<IDXGIOutputDuplication>, out: Option<Stream>,
    /// Size of the last picture that came in, and of the screen when we began
    src: (i32, i32), base: (i32, i32), hdr: bool, sdr_scale: f32, cur: Cursor, /** The pointer `cur` was made from */ shape: HCURSOR,
    cap: ScreenCapture, shot_cap: ScreenCapture, use_dup: bool, /** When the pointer was last on this screen */ pointer_at: i64, /** Duplication failed: not before this */ no_dup: i64, dirty: bool, game_up: bool, display_gen: i32, probe_hits: i32,
    last_new: i64, probe_end: i64, next_probe: i64, shot_since: i64, next_dup: i64, missed_at: i64, have_image: bool, resized: bool, shot: Option<Shot>,
}

impl<'a> Pipeline<'a> {
    fn new(v: &'a Video, mon: HMONITOR, set: Arc<Settings>) -> Result<(Self, IDXGIAdapter1)> {
        let (ad, output) = find_output(mon).at("FindOutput")?;
        let r = unsafe { output.GetDesc()? }.DesktopCoordinates;
        let p = Self {
            v, cursor: set.cursor, set, mon, gpu: Gpu::new(&ad)?, output, dup: None, out: None, src: (0, 0), base: (r.right - r.left, r.bottom - r.top), hdr: false, sdr_scale: 1., cur: Cursor::default(), shape: HCURSOR::default(),
            cap: ScreenCapture::default(), shot_cap: ScreenCapture::default(), use_dup: false, pointer_at: 0, no_dup: 0, dirty: false, game_up: false, display_gen: VIDEO.display_gen.load(Relaxed), probe_hits: 0,
            last_new: 0, probe_end: 0, next_probe: 0, shot_since: 0, next_dup: 0, missed_at: 0, have_image: false, resized: false, shot: None,
        };
        Ok((p, ad))
    }
    /// Gets everything ready to make a video, and tells the ring what is coming.
    fn open_stream(&mut self, ad: &IDXGIAdapter1) -> Result<()> {
        let (s, g, (mw, mh)) = (self.set.clone(), &self.gpu, self.base);
        let ar = aspect_ratio(s.aspect); // stretch: the frame has the wanted shape and the picture fills it
        let h = if s.height != 0 { s.height } else { mh } & !1;
        let w = (if ar != 0. { h as f64 * ar } else if s.height != 0 { h as f64 * 16. / 9. } else { mw as f64 }).round() as i32 & !1;
        let thumb_h = 180;
        let thumb_w = (w * thumb_h / h + 1) & !1;
        let mut enc = Err(E_FAIL.into()); // preferred codec first, then whatever the GPU has
        for c in [s.codec, HEVC, H264] { enc = Encoder::new(g, ad, c, w, h, s.fps, s.bitrate); if enc.is_ok() { break } }
        let enc = enc?;
        if enc.codec != s.codec { app::warn(&format!("This GPU can't encode the selected codec. Using {}", if enc.codec == HEVC { "HEVC" } else { "H.264" }), "") }
        RING.reset(StreamConfig { codec: enc.codec, width: w, height: h, fps: s.fps, audio_tracks: if s.separate_tracks { 2 } else { 1 }, private: vec![] });
        log!("video: {mw}x{mh} -> {w}x{h}@{} codec={} {} Mbps", s.fps, enc.codec, s.bitrate);
        self.out = Some(Stream { enc, clean: g.texture(w, h, None)?, comp: g.texture(w, h, None)?, thumb: g.texture(thumb_w, thumb_h, None)?, thumb_stage: g.staging(thumb_w, thumb_h)?, thumb_w, thumb_h, thumb_pending: false, w, h, scratch: vec![], seq: vec![], sets: Sets::default(), sent_private: false });
        Ok(())
    }

    fn read_hdr(&mut self) -> Result<()> { unsafe {
        // HDR state and mode can change under us, so ask again through a fresh factory.
        let d = match find_output(self.mon) { Ok((_, o)) => o.GetDesc1()?, Err(_) => self.output.GetDesc1().at("GetDesc1")? };
        self.hdr = d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        if !self.hdr { return Ok(()) }
        self.sdr_scale = 80. / 200.;
        let (mut np, mut nm) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() { return Ok(()) }
        let (mut p, mut m) = (vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize], vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize]);
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, p.as_mut_ptr(), &mut nm, m.as_mut_ptr(), None).is_err() { return Ok(()) }
        for p in p.iter().take(np as usize) {
            let mut n = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            n.header = DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, size: size_of_val(&n) as u32, adapterId: p.sourceInfo.adapterId, id: p.sourceInfo.id };
            if DisplayConfigGetDeviceInfo(&mut n.header) != 0 || n.viewGdiDeviceName != d.DeviceName { continue }
            let mut w = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            w.header = DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, size: size_of_val(&w) as u32, adapterId: p.targetInfo.adapterId, id: p.targetInfo.id };
            if DisplayConfigGetDeviceInfo(&mut w.header) == 0 && w.SDRWhiteLevel != 0 { self.sdr_scale = 1000. / w.SDRWhiteLevel as f32 }
        }
        Ok(())
    } }
    fn open_dup(&mut self) -> Result<()> { unsafe {
        self.dup = None;
        self.read_hdr()?;
        let f = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
        let r = self.output.DuplicateOutput1(&self.gpu.dev, 0, if self.hdr { &f } else { &f[1..] });
        self.dup = Some(match r { Err(e) if e.code() == DXGI_ERROR_UNSUPPORTED || e.code() == E_INVALIDARG => self.output.DuplicateOutput(&self.gpu.dev)?, r => r? });
        Ok(())
    } }
    /// Another screen, resolution or HDR state: open everything again.
    fn reopen(&mut self) { self.cap.stop(); self.shot_cap.stop(); self.dup = None; self.use_dup = false; self.cur.visible = false; self.next_dup = 0 }

    fn stretch(&self) -> bool { aspect_ratio(self.set.aspect) > 0. }
    /// Scales a new picture into the video frame.
    fn take(&mut self, dup: Option<&ID3D11Texture2D>) -> bool {
        let (Some(o), Some(t)) = (&self.out, dup.or(self.cap.texture())) else { return false };
        let Some(size) = self.gpu.blit(t, &o.clean, o.w, o.h, self.stretch(), self.sdr_scale) else { return false };
        self.src = size;
        self.have_image = true;
        self.resized = self.set.height == 0 && self.set.aspect == 0 && self.src != self.base;
        true
    }
    fn cursor_ready(&self) -> bool { self.cur.visible && self.cur.normal.is_some() && self.src.0 != 0 }
    /// Full-size still from the raw desktop image, independent of the video size.
    fn render_shot(&mut self, dup: Option<&ID3D11Texture2D>, o: ShotOptions) {
        let Some(t) = dup.or(self.shot_cap.texture()) else { return };
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { t.GetDesc(&mut d) };
        let h = if o.height != 0 { o.height } else { d.Height as i32 };
        let w = (h as f64 * if o.aspect != 0. { o.aspect } else { d.Width as f64 / d.Height as f64 }).round() as i32;
        let g = &self.gpu;
        let Ok(to) = g.texture(w, h, None) else { return };
        let Some(size) = g.blit(t, &to, w, h, true, self.sdr_scale) else { return };
        self.src = size;
        if o.cursor && self.cursor_ready() { g.draw_cursor(&self.cur, &to, w, h, true, size) }
        let Ok(stage) = g.staging(w, h) else { return };
        g.unbind();
        unsafe { g.ctx.CopyResource(&stage, &to.t) };
        self.shot = Some(Shot { stage, w, h, age: 0 });
    }
    fn finish_shot(&mut self) {
        let Some(s) = self.shot.take() else { return };
        let img = self.gpu.read(&s.stage, s.w, s.h).unwrap_or_default();
        { let mut m = lock(&self.v.m); m.shot = img; m.shot_want = None; m.shot_done = true }
        self.v.cv.notify_all();
    }
    fn pointer_here(&self) -> bool {
        let (mut i, r) = (CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() }, monitor_info(self.mon).rcMonitor);
        unsafe { GetCursorInfo(&mut i) }.is_ok() && i.flags == CURSOR_SHOWING && unsafe { PtInRect(&r, i.ptScreenPos) }.as_bool()
    }
    /// Where the pointer is and what it looks like, for graphics capture: that leaves it out.
    fn follow_pointer(&mut self) { unsafe {
        let mut i = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
        self.cur.visible = GetCursorInfo(&mut i).is_ok() && i.flags == CURSOR_SHOWING && !i.hCursor.is_invalid();
        if !self.cur.visible { return }
        if i.hCursor != self.shape {
            self.shape = i.hCursor;
            let (at, visible) = (self.cur.pos, self.cur.visible);
            self.cur = pointer_shape(&self.gpu, i.hCursor).unwrap_or_default();
            (self.cur.pos, self.cur.visible) = (at, visible);
        }
        let r = monitor_info(self.mon).rcMonitor;
        self.cur.pos = POINT { x: i.ptScreenPos.x - self.cur.hot.x - r.left, y: i.ptScreenPos.y - self.cur.hot.y - r.top };
    } }
    fn load_cursor(&mut self, dup: &IDXGIOutputDuplication, bytes: u32) {
        let (mut b, mut need, mut si) = (vec![0u8; bytes as usize], 0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
        if unsafe { dup.GetFramePointerShape(bytes, b.as_mut_ptr() as _, &mut need, &mut si) }.is_err() { return }
        let mono = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let (w, h, pitch) = (si.Width as usize, si.Height as usize / if mono { 2 } else { 1 }, si.Pitch as usize);
        if w == 0 || h == 0 || b.len() < pitch * si.Height as usize || pitch < if mono { w.div_ceil(8) } else { w * 4 } { return }
        let (mut n, mut inv, mut has) = (vec![0u32; w * h], vec![0u32; w * h], false);
        for y in 0..h { for x in 0..w {
            let k = y * w + x;
            if mono {
                let bit = |y: usize| b[y * pitch + x / 8] & 0x80 >> (x & 7) != 0;
                match (bit(y), bit(y + h)) { (false, x) => n[k] = if x { 0xffffffff } else { 0xff000000 }, (true, true) => { inv[k] = 0xffffffff; has = true } _ => {} }
            } else {
                let c = u32::from_le_bytes(b[y * pitch + x * 4..][..4].try_into().unwrap());
                if si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 { n[k] = c }
                else if c >> 24 == 0 { n[k] = c | 0xff000000 } else if c & 0xffffff != 0 { inv[k] = c | 0xff000000; has = true }
            }
        } }
        let (w, h) = (w as i32, h as i32);
        self.shape = HCURSOR::default();
        self.cur = Cursor { normal: self.gpu.texture(w, h, Some(&n)).ok(), invert: if has { self.gpu.texture(w, h, Some(&inv)).ok() } else { None }, w, h, ..self.cur };
    }

    /// Grab the newest desktop image, if there is one. Only blocks for the very first.
    fn capture(&mut self, now: i64) -> Result<()> {
        let g = VIDEO.display_gen.load(Relaxed);
        if self.display_gen != g { self.display_gen = g; self.reopen(); self.next_dup = now + 1_000_000 }
        if self.use_dup { return self.capture_dup(now) }
        // While graphics capture runs, Windows stops using the graphics card's own mouse pointer and draws it 60 times a second, even
        // when it is left out of the picture. Duplication doesn't do that but costs a fast game more, so it only runs with the pointer out.
        if self.pointer_here() { self.pointer_at = now }
        if self.pointer_at != 0 && now - self.pointer_at < HNS && now >= self.no_dup {
            if self.cap.running() { self.cap.stop(); self.shot_cap.stop(); self.dup = None; self.dirty = false; self.next_dup = now }
            let r = self.capture_dup(now);
            self.still(now);
            return r;
        }
        if !self.cap.running() {
            if now < self.next_dup { return Ok(()) }
            self.dup = None;
            if self.read_hdr().is_err() || !self.cap.start(&self.gpu.dev, self.mon, self.hdr) { self.use_dup = true; return self.capture_dup(now) }
            self.last_new = now;
            self.dirty = false;
            if !self.have_image { for _ in 0..60 { self.dirty = self.cap.latest(); if self.dirty || self.cap.closed() { break } sleep(2) } }
        }
        unsafe { self.gpu.dev.GetDeviceRemovedReason()? };
        self.dirty |= self.cap.latest();
        if self.cap.closed() { self.cap.stop(); self.dirty = false; self.next_dup = now + 2_500_000; return Ok(()) }
        if self.dirty && !self.v.hold.load(Relaxed) && self.take(None) { self.dirty = false; self.last_new = now; self.dup = None }
        self.still(now);
        self.seed();
        self.probe(now);
        if self.cursor { self.follow_pointer() }
        Ok(())
    }
    /// A screenshot gets a capture of its own for a moment: it has its own say about the cursor, and is sure to be up to date.
    fn still(&mut self, now: i64) {
        let want = lock(&self.v.m).shot_want;
        let Some(o) = want else { return self.shot_cap.stop() };
        if self.shot.is_some() { return }
        if !self.shot_cap.running() {
            if now - self.shot_since < 1_000_000 { return }
            self.shot_since = now;
            if !self.shot_cap.start(&self.gpu.dev, self.mon, self.hdr) { return }
        }
        if !self.shot_cap.latest() { return }
        if o.cursor { self.follow_pointer() }
        self.render_shot(None, o);
        unsafe { self.gpu.ctx.Flush() };
        self.shot_cap.stop();
    }
    /// The next picture or pointer change from duplication, noting where the pointer is.
    fn acquire(&mut self) -> Result<(IDXGIOutputDuplication, DXGI_OUTDUPL_FRAME_INFO, Option<IDXGIResource>)> {
        let d = self.dup.clone().ok_or(E_POINTER)?;
        let (mut fi, mut res) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
        unsafe { d.AcquireNextFrame(0, &mut fi, &mut res)? };
        if fi.LastMouseUpdateTime != 0 { self.cur.visible = fi.PointerPosition.Visible.as_bool(); self.cur.pos = fi.PointerPosition.Position }
        if fi.PointerShapeBufferSize != 0 { self.load_cursor(&d, fi.PointerShapeBufferSize) }
        Ok((d, fi, res))
    }
    /// A game in true exclusive fullscreen may bypass the compositor. If its picture stands still, see whether duplication gets more.
    fn probe(&mut self, now: i64) {
        if self.dup.is_none() {
            if !self.game_up || now - self.last_new < 15_000_000 || now < self.next_probe { return }
            self.next_probe = now + 100_000_000;
            if self.open_dup().is_ok() { self.probe_hits = 0; self.probe_end = now + 4_000_000 }
            return;
        }
        let r = self.acquire();
        if let Ok((d, fi, _)) = &r { if fi.LastPresentTime != 0 { self.probe_hits += 1 } unsafe { _ = d.ReleaseFrame() } }
        if self.probe_hits >= 5 { log!("video: exclusive fullscreen, using duplication"); self.use_dup = true; self.cap.stop(); self.shot_cap.stop() }
        else if now > self.probe_end || r.is_err_and(|e| e.code() != DXGI_ERROR_WAIT_TIMEOUT) { self.dup = None }
    }
    fn capture_dup(&mut self, now: i64) -> Result<()> {
        if self.dup.is_none() {
            if now < self.next_dup { return Ok(()) }
            if let Err(e) = self.open_dup() {
                self.next_dup = if self.use_dup { now + 2_500_000 } else { now }; self.no_dup = now + 25_000_000; self.use_dup = false;
                return if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET { Err(e) } else { Ok(()) };
            }
        }
        let (want, hold) = (if self.use_dup && self.shot.is_none() { lock(&self.v.m).shot_want } else { None }, self.v.hold.load(Relaxed));
        let (d, fi, res) = match self.acquire() {
            Ok(f) => f,
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => { // still since a held frame: catch up
                if self.missed_at != 0 && !hold && now - self.missed_at > 2_000_000 { self.missed_at = 0; self.have_image = false }
                self.seed();
                return Ok(());
            }
            Err(e) => { self.dup = None; self.next_dup = now; self.use_dup = false; return if e.code() == DXGI_ERROR_DEVICE_REMOVED { Err(e) } else { Ok(()) } }
        };
        if fi.LastPresentTime != 0 && let Some(t) = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
            if hold { self.missed_at = now } else if self.take(Some(&t)) { self.missed_at = 0 }
            if let Some(o) = want { self.render_shot(Some(&t), o) }
            unsafe { self.gpu.ctx.Flush() };
        }
        unsafe { _ = d.ReleaseFrame() };
        self.seed();
        Ok(())
    }
    /// A new duplication starts with an empty image and only fills in once something is drawn. Until then, start from an
    /// ordinary screen copy so a still desktop isn't recorded as black.
    fn seed(&mut self) {
        let Some(o) = &self.out else { return };
        if self.have_image { return }
        self.have_image = true;
        if let Some(t) = gdi_grab(self.mon, &ShotOptions { height: o.h, aspect: o.w as f64 / o.h as f64, cursor: false }) && t.w == o.w { unsafe { self.gpu.ctx.UpdateSubresource(&o.clean.t, 0, None, t.px.as_ptr() as _, o.w as u32 * 4, 0) } }
    }

    fn submit(&mut self, ts: i64) -> Result<()> {
        let (ready, stretch, v, g) = (self.cursor && self.cursor_ready(), self.stretch(), self.v, &self.gpu);
        let Some(o) = &mut self.out else { return Ok(()) };
        // Encoder is behind: the previous frame just lasts longer.
        let Some((s, y, uv)) = o.enc.next_frame(g)? else { v.dropped.fetch_add(1, Relaxed); return Ok(()) };
        let mut src = &o.clean;
        if ready {
            g.unbind();
            unsafe { g.ctx.CopyResource(&o.comp.t, &o.clean.t) };
            g.draw_cursor(&self.cur, &o.comp, o.w, o.h, stretch, self.src);
            src = &o.comp;
        }
        let (w, h, c) = (o.w as f32, o.h as f32, Consts::default());
        g.convert(&y, w, h, Shader::Y, &src.srv, &c);
        g.convert(&uv, w / 2., h / 2., Shader::Uv, &src.srv, &c);
        g.unbind();
        unsafe { g.ctx.Flush() };
        if v.force_key.swap(false, Relaxed) { o.enc.force_key() }
        o.enc.send(s, ts)?;
        v.frames.fetch_add(1, Relaxed);
        Ok(())
    }
    fn pump(&mut self) -> Result<()> {
        let Some(Stream { enc, scratch, seq, sets, sent_private, .. }) = &mut self.out else { return Ok(()) };
        let codec = enc.codec;
        enc.pump(|ts, key, p| {
            if codec == AV1 { clean_av1(p, scratch, key.then_some(&mut *seq)) } else { clean_nal(p, codec == HEVC, scratch, key.then_some(&mut *sets)) }
            if key && !*sent_private {
                let v = match codec { AV1 => make_av1c(seq), HEVC => make_hvcc(sets), _ => make_avcc(sets) };
                if v.is_empty() { log!("video: no parameter sets in the first keyframe") } else { RING.set_private(v); *sent_private = true }
            }
            RING.append(0, ts, key, scratch);
        })
    }
    fn thumbs(&mut self) {
        if let Some(s) = &mut self.shot { s.age += 1; if s.age > 1 { self.finish_shot() } } // one frame later, so the GPU is done and we don't wait
        let (Some(o), g) = (&mut self.out, &self.gpu) else { return };
        if o.thumb_pending {
            o.thumb_pending = false;
            if let Some(t) = g.read(&o.thumb_stage, o.thumb_w, o.thumb_h) { let mut m = lock(&self.v.m); m.thumb = t; m.thumb_have = m.thumb_want }
            self.v.cv.notify_all();
        } else {
            { let m = lock(&self.v.m); if m.thumb_have == m.thumb_want { return } }
            g.reduce(&o.thumb, o.thumb_w, o.thumb_h, &o.clean, o.w, o.h);
            unsafe { g.ctx.CopyResource(&o.thumb_stage, &o.thumb.t); g.ctx.Flush() };
            o.thumb_pending = true;
        }
    }
    /// Moves on to another screen without a new encoder. False if only a restart will do.
    fn switch_to(&mut self, m: HMONITOR) -> bool {
        if self.set.height == 0 && !(self.set.aspect != 0 && REC.active()) { return false } // output follows the screen size
        let Ok((ad, out)) = find_output(m) else { return true };
        let same = || -> Result<bool> { unsafe { Ok(self.gpu.dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid == ad.GetDesc()?.AdapterLuid) } };
        if !same().unwrap_or(false) { return false }
        self.reopen();
        self.output = out;
        self.mon = m;
        self.v.live.store(m.0 as isize, Relaxed);
        true
    }
}

/// One still of a screen at full quality. Shares the running capture when there is one.
pub fn grab_screen(m: HMONITOR, o: ShotOptions) -> Option<Image> {
    // Anything that moves (every game) delivers a drawn frame within milliseconds. No frame means the screen is still, and then a plain copy is exact.
    if let Some(i) = VIDEO.shoot(m, o, 300) { return Some(i) }
    if !VIDEO.capturing(m) {
        let once = Video::new();
        lock(&once.m).shot_want = Some(o);
        if let Ok((mut p, _)) = Pipeline::new(&once, m, settings()) {
            for _ in 0..40 { if p.capture(now()).is_err() || p.shot.is_some() { break } sleep(10) }
            p.finish_shot();
            let i = std::mem::take(&mut lock(&once.m).shot);
            if i.w > 0 { return Some(i) }
        }
    }
    gdi_grab(m, &o)
}

/// Whether there is something to record. Switches that need no new encoder are read again a few times a second.
struct Wanted { s: Arc<Settings>, at: i64, name: String, skip: bool }
impl Wanted {
    fn check(&mut self, t: &Target) -> bool {
        let n = now();
        if n - self.at > 2_500_000 || t.name != self.name { self.at = n; self.s = settings(); self.name = t.name.clone(); self.skip = is_skipped(&self.s, &self.name) }
        self.s.desktop_capture || (t.game && !self.skip) || REC.active()
    }
}

impl Video {
    const fn new() -> Self {
        let m = Shared { thumb_want: 0, thumb_have: 0, thumb: Image { w: 0, h: 0, px: vec![] }, shot_want: None, shot_done: false, shot: Image { w: 0, h: 0, px: vec![] } };
        Self { thread: Mutex::new(None), run: AtomicBool::new(false), m: Mutex::new(m), cv: Condvar::new(), live: AtomicIsize::new(0), frames: AtomicU64::new(0), dropped: AtomicU64::new(0), force_key: AtomicBool::new(false), idle: AtomicBool::new(false), display_gen: AtomicI32::new(0), hold: AtomicBool::new(false) }
    }
    pub fn start(&'static self) { self.stop(); self.idle.store(false, Relaxed); self.run.store(true, Relaxed); *lock(&self.thread) = Some(std::thread::spawn(|| self.main())) }
    pub fn stop(&self) { self.run.store(false, Relaxed); if let Some(t) = lock(&self.thread).take() { _ = t.join() } }
    fn running(&self) -> bool { self.run.load(Relaxed) }
    pub fn capturing(&self, m: HMONITOR) -> bool { self.running() && self.live.load(Relaxed) == m.0 as isize }

    /// A small picture of what is being recorded right now.
    pub fn grab_thumb(&self, wait_ms: u64) -> Image {
        let mut m = lock(&self.m);
        m.thumb_want += 1;
        let want = m.thumb_want;
        self.cv.wait_timeout_while(m, Duration::from_millis(wait_ms), |m| m.thumb_have < want).unwrap_or_else(|e| e.into_inner()).0.thumb.clone()
    }
    fn shoot(&self, m: HMONITOR, o: ShotOptions, wait_ms: u64) -> Option<Image> {
        if !self.capturing(m) { return None }
        let mut s = lock(&self.m);
        s.shot_done = false; s.shot_want = Some(o);
        let (mut s, t) = self.cv.wait_timeout_while(s, Duration::from_millis(wait_ms), |s| !s.shot_done).unwrap_or_else(|e| e.into_inner());
        if t.timed_out() { s.shot_want = None; return None }
        Some(std::mem::take(&mut s.shot)).filter(|i| i.w > 0)
    }

    fn nap(&self, ms: i32) { for _ in 0..ms / 50 { if self.running() { sleep(50) } } }
    fn main(&self) {
        name_thread("video");
        let _com = Com::mta();
        let mut task = 0;
        let mm = unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task) };
        let timer = unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) }.map(File);
        let (mut failures, mut wanted) = (0, Wanted { s: settings(), at: 0, name: String::new(), skip: false });
        while self.running() {
            let t = target();
            let idle = !wanted.check(&t);
            self.idle.store(idle, Relaxed);
            if idle || t.monitor.is_invalid() { self.nap(200); continue }
            let r = self.record(&t, &mut wanted, timer.as_ref().ok(), &mut failures);
            self.live.store(0, Relaxed);
            if let Err(e) = r {
                log!("video: restarting after {}", Hr(&e));
                failures += 1;
                if failures == 4 { app::warn("Screen capture isn't available. Retrying until it is.", "") }
                self.nap((500 * failures).min(3000));
            }
        }
        if let Ok(h) = mm { unsafe { _ = AvRevertMmThreadCharacteristics(h) } }
    }
    /// Records until something changes that needs a new encoder, or there is nothing left to record.
    fn record(&self, t: &Target, wanted: &mut Wanted, timer: Option<&File>, failures: &mut i32) -> Result<()> {
        let s = settings();
        let (mut p, ad) = Pipeline::new(self, t.monitor, s.clone())?;
        p.open_stream(&ad)?;
        drop(ad);
        self.live.store(t.monitor.0 as isize, Relaxed);
        let (origin, mut n, fps) = (now(), 0i64, s.fps as i64);
        while self.running() {
            // Frame n belongs at origin + n/fps on the QPC clock the audio uses too.
            let (mut due, mut at) = (origin + n * HNS / fps, now());
            if at < due {
                match timer { Some(h) => unsafe { _ = SetWaitableTimerEx(h.0, &(at - due), 0, None, None, None, 0); WaitForSingleObject(h.0, 100); } None => sleep(((due - at) / 10_000) as u32) }
                at = now();
            }
            let late = (at - due) * fps / HNS;
            if late > 0 {
                if at - due > 10 * HNS { log!("video: {} s gap (sleep?), new buffer", (at - due) / HNS); break }
                n += late; self.dropped.fetch_add(late as u64, Relaxed); due = origin + n * HNS / fps;
            }
            let t = target();
            if !wanted.check(&t) { self.idle.store(true, Relaxed); break } // game closed or skipped, desktop capture off: let go of the GPU; the buffer stays saveable
            p.cursor = wanted.s.cursor;
            if !t.monitor.is_invalid() && t.monitor != p.mon && !p.switch_to(t.monitor) { break }
            p.game_up = t.game && t.foreground;
            // Desktop capture off + alt-tabbed out of the game: hold the last game frame instead of showing the desktop.
            if wanted.s.desktop_capture || t.foreground || REC.active() { p.capture(at)? }
            if p.resized && !REC.active() { break } // "In-game" size follows the game's resolution
            p.submit(due - HNS / fps)?; // pictures wait up to two frames in the capture buffers: this puts them back in time with the sound
            p.pump()?;
            p.thumbs();
            n += 1;
            if n > fps * 5 { *failures = 0 }
        }
        Ok(())
    }
}
