//! The media viewer beside the overlay: plays a clip or shows a screenshot.
//!
//! Media Foundation's media engine decodes on the GPU and keeps sound in sync; we fetch its frames and draw them with the
//! controls on top. Everything here exists only while the viewer is open, except the graphics device, which is made ready when
//! the overlay opens. The window never takes the focus, so the overlay stays active and passes its keys on.
use crate::common::*;
use crate::gfx::*;
use crate::image::*;
use crate::log;
use crate::settings::settings;
use crate::{app, sidebar};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::*};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::DefSubclassProc;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const WM_ENGINE: u32 = WM_APP + 40;
const WM_TICK: u32 = WM_APP + 41;
const WM_IMAGE: u32 = WM_APP + 42;
const WM_READY: u32 = WM_APP + 43;

/// Which file is being shown; answers meant for an earlier one are ignored.
static TURN: AtomicI32 = AtomicI32::new(0);
/// Workers that still hold on to a file or the media engine.
static BUSY: AtomicI32 = AtomicI32::new(0);
pub fn wait() { for _ in 0..200 { if BUSY.load(SeqCst) == 0 { break } sleep(10) } }

#[derive(Clone, Copy, PartialEq, Default)]
enum Drag { #[default] No, Seek, Volume, Move }
#[derive(Default)]
struct State {
    h: Cell<HWND>, mon: Cell<RECT>, scale: Cell<f32>, w: Cell<f32>, ht: Cell<f32>, vw: Cell<f32>, vh: Cell<f32>, m: Mouse,
    dev: RefCell<Option<ID3D11Device>>, mt: RefCell<Option<ID3D11Multithread>>, canvas: RefCell<Option<Canvas>>,
    eng: RefCell<Option<IMFMediaEngineEx>>, media: RefCell<Option<Arc<Media>>>, vid: RefCell<Option<ID3D11Texture2D>>, pic: RefCell<Option<ID2D1Bitmap>>,
    /// What was shown before, until the next one has loaded
    old: RefCell<Option<(ID2D1Bitmap, i32, i32)>>,
    path: RefCell<String>, title: RefCell<String>, info: RefCell<String>,
    image: Cell<bool>, playing: Cell<bool>, ended: Cell<bool>, failed: Cell<bool>, has_frame: Cell<bool>, confirm: Cell<bool>, muted: Cell<bool>,
    size: Cell<(i32, i32)>, dur: Cell<f64>, bytes: Cell<f64>,
    drag: Cell<Drag>, drag_val: Cell<f64>, grab: Cell<(i32, i32)>, after: RefCell<Option<Job>>,
    /// Where it was dragged to and on which screen, kept until the app closes
    moved: Cell<Option<(i32, i32, RECT)>>,
    pacer: RefCell<Option<Arc<Pacer>>>, until: Cell<i64>, warm: RefCell<Option<Arc<Mutex<Warm>>>>,
    drawing: Cell<bool>, seeking: Cell<bool>, now: Cell<f64>, queued: RefCell<Vec<Job>>,
    owner: Cell<HWND>, name_host: Cell<HWND>, name_edit: Cell<HWND>, name_font: Cell<HFONT>,
    /// Where to go on after the file was let go of; < 0 = nowhere
    resume: Cell<f64>, resume_play: Cell<bool>,
}
keep!(s: State = { let s = State::default(); s.m.away(); s.resume.set(-1.); s });

/// Wakes the window once per screen refresh while the picture can change.
struct Pacer { stop: AtomicBool, queued: AtomicBool, go: isize }
impl Pacer { fn go(&self) -> HANDLE { HANDLE(self.go as _) } }
impl Drop for Pacer { fn drop(&mut self) { unsafe { _ = CloseHandle(self.go()) } } }
fn wake(ms: i64) { let s = s(); s.until.set(s.until.get().max(now() + ms * 10000)); if let Some(p) = &*s.pacer.borrow() { unsafe { _ = SetEvent(p.go()) } } }

#[implement(IMFMediaEngineNotify)]
struct Notify { h: isize, turn: i32 }
impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, e: u32, a: usize, b: u32) -> Result<()> {
        if e == MF_MEDIA_ENGINE_EVENT_NOTIFYSTABLESTATE.0 as u32 { return unsafe { SetEvent(HANDLE(a as _)) } }
        if e == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 { log!("preview: can't play ({a}, 0x{b:08x})") }
        post(HWND(self.h as _), WM_ENGINE, e as usize, self.turn as isize);
        Ok(())
    }
}

// The slow parts happen away from the UI thread. Creating a graphics device takes several screen refreshes:
#[derive(Default)]
struct Warm(Option<ID3D11Device>);
unsafe impl Send for Warm {}
fn make_device() -> Option<ID3D11Device> { unsafe {
    let (mut d, mut c) = (None, None);
    let r = D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut c));
    match r.and_then(|_| c.unwrap().cast::<ID3D11Multithread>()) { Ok(m) => { _ = m.SetMultithreadProtected(true); d } Err(e) => { log!("preview: no graphics device {}", Hr(&e)); None } }
} }
/// When the overlay opens, so that the viewer opens without a hitch.
pub fn prewarm() {
    keep!(mta: Option<CO_MTA_USAGE_COOKIE> = unsafe { CoIncrementMTAUsage() }.ok());
    _ = mta();
    let mut w = s().warm.borrow_mut();
    if w.is_some() { return }
    let warm = Arc::new(Mutex::new(Warm::default()));
    *w = Some(warm.clone());
    std::thread::spawn(move || {
        let _com = Com::mta();
        { let mut d = lock(&warm); if d.0.is_none() { d.0 = make_device() } }
        drop(warm);
        _ = unsafe { CoCreateInstance::<_, IMFMediaEngineClassFactory>(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER) }; // loads its libraries
    });
}
pub fn cool() { s().warm.take(); }

// ...and so can opening a file, on a disk that has gone to sleep. The worker holds the lock until everything is set up.
#[derive(Default)]
struct Opened { eng: Option<IMFMediaEngineEx>, bytes: Option<IMFByteStream>, failed: bool, size: f64 }
unsafe impl Send for Opened {}
#[derive(Default)]
struct Media { m: Mutex<Opened>, dead: AtomicBool }
impl Media {
    fn kill(&self) { self.dead.store(true, SeqCst); let mut o = lock(&self.m); unsafe { if let Some(e) = o.eng.take() { _ = e.Shutdown() } if let Some(b) = o.bytes.take() { _ = b.Close() } } }
    fn open(&self, o: &mut Opened, path: &str, dev: &ID3D11Device, notify: Notify, vol: f64, muted: bool) -> Result<()> { unsafe {
        if self.dead.load(SeqCst) { return Err(E_ABORT.into()) }
        o.size = file_size(path);
        let bytes = o.bytes.insert(MFCreateFile(MF_ACCESSMODE_READ, MF_OPENMODE_FAIL_IF_NOT_EXIST, MF_FILEFLAGS_ALLOW_WRITE_SHARING, &w(path))?).clone();
        let make: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        let (mut token, mut dm) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut dm)?;
        let dm = dm.ok_or(E_POINTER)?;
        dm.ResetDevice(dev, token)?;
        let at = attributes_store(3)?;
        at.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &IMFMediaEngineNotify::from(notify))?;
        at.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &dm)?;
        at.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
        let e = o.eng.insert(make.CreateInstance(0, &at)?.cast::<IMFMediaEngineEx>()?);
        _ = e.SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC); _ = e.SetVolume(vol); _ = e.SetMuted(muted);
        e.SetSourceFromByteStream(&bytes, &BSTR::from("clip.mp4"))
    } }
}
fn file_size(p: &str) -> f64 { let mut d = WIN32_FILE_ATTRIBUTE_DATA::default(); unsafe { _ = GetFileAttributesExW(&w(p), GetFileExInfoStandard, &mut d as *mut _ as _) }; ((d.nFileSizeHigh as u64) << 32 | d.nFileSizeLow as u64) as f64 }

fn clock(t: f64) -> String { let n = (t + 0.005) as i64; if n >= 3600 { format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60) } else { format!("{:02}:{:02}", n / 60, n % 60) } }
pub fn refresh() { redraw(s().h.get()) }
fn eng() -> Option<IMFMediaEngineEx> { s().eng.borrow().clone() }
fn after(f: impl FnOnce() + 'static) { *s().after.borrow_mut() = Some(Box::new(f)) }
// The engine must never be called while the graphics lock is held: it may be waiting for that lock itself, and both would wait
// forever. So its state is read before drawing, and anything asked of it while drawing is done right after.
fn queued(f: impl FnOnce() + 'static) -> Option<Job> { let f: Job = Box::new(f); if s().drawing.get() { s().queued.borrow_mut().push(f); None } else { Some(f) } }
fn set_volume(v: i32) { if let Some(f) = queued(move || if let Some(e) = eng() { let k = v as f64 / 100.; unsafe { _ = e.SetVolume(k * k); _ = e.SetMuted(s().muted.get()) } }) { f() } }
fn seek(t: f64, rough: bool) {
    let f = queued(move || {
        let (s, Some(e)) = (s(), eng()) else { return };
        if s.dur.get() <= 0. { return }
        s.ended.set(false);
        _ = unsafe { e.SetCurrentTimeEx(t.clamp(0., (s.dur.get() - 0.02).max(0.)), if rough { MF_MEDIA_ENGINE_SEEK_MODE_APPROXIMATE } else { MF_MEDIA_ENGINE_SEEK_MODE_NORMAL }) };
        wake(1500);
    });
    if let Some(f) = f { f() }
}
/// Follows what the engine really does, and says if that was a change. It goes on by itself when a clip that reached its end is
/// moved back: without this the sound plays on while the picture stands still.
fn sync() -> bool {
    let (s, Some(e)) = (s(), eng()) else { return false };
    if s.failed.get() || unsafe { e.IsSeeking() }.as_bool() { return false }
    let (ended, paused) = unsafe { (e.IsEnded().as_bool(), e.IsPaused().as_bool()) };
    let was = (s.ended.replace(ended), s.playing.replace(!ended && !paused));
    was != (s.ended.get(), s.playing.get())
}
fn play_pause() {
    let f = queued(|| {
        let (s, Some(e)) = (s(), eng()) else { return };
        if s.failed.get() { return }
        if s.playing.get() { _ = unsafe { e.Pause() }; s.playing.set(false) } else { if s.ended.get() { seek(0., false) } _ = unsafe { e.Play() }; s.playing.set(true) }
        wake(1500); refresh();
    });
    if let Some(f) = f { f() }
}

// ---- renaming ----------------------------------------------------------------
// The box is a small window of its own: an ordinary child would be hidden behind the video surface.
/// The name being typed in the viewer, if any.
pub fn draft() -> Option<String> { let e = s().name_edit.get(); (!e.is_invalid()).then(|| window_text(e)) }
pub fn end_rename(save: bool) {
    let s = s();
    if s.name_host.get().is_invalid() { return }
    let (name, path, had) = (draft().unwrap_or_default(), path(), unsafe { GetFocus() } == s.name_edit.take());
    let host = s.name_host.take();
    if had { focus(s.owner.get()) }
    unsafe { _ = DestroyWindow(host); _ = DeleteObject(s.name_font.take().into()) }
    sidebar::refresh(); refresh();
    if save { sidebar::rename_media(&path, &name) }
}
unsafe extern "system" fn name_edit(h: HWND, u: u32, a: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    let key = VIRTUAL_KEY(a.0 as u16);
    if (u == WM_CHAR || u == WM_KEYDOWN) && (key == VK_RETURN || key == VK_ESCAPE) { if u == WM_KEYDOWN { end_rename(key == VK_RETURN) } return LRESULT(0) }
    unsafe { DefSubclassProc(h, u, a, l) }
}
unsafe extern "system" fn name_host(h: HWND, u: u32, a: WPARAM, l: LPARAM) -> LRESULT { unsafe {
    match u {
        WM_CTLCOLOREDIT => return color_box(a),
        WM_PAINT => { let mut p = PAINTSTRUCT::default(); let dc = BeginPaint(h, &mut p); let mut r = RECT::default(); _ = GetClientRect(h, &mut r); FillRect(dc, &r, *box_brush()); let c = accent(); let e = CreateSolidBrush(COLORREF(c >> 16 | c & 0xff00 | (c & 255) << 16)); FrameRect(dc, &r, e); _ = DeleteObject(e.into()); _ = EndPaint(h, &p); }
        WM_COMMAND => if high(a.0) == EN_CHANGE { sidebar::refresh() },
        WM_ACTIVATE => if low(a.0) == WA_INACTIVE && h == s().name_host.get() && !app::testing() { post(h, WM_APP, 0, 0); },
        WM_APP => if h == s().name_host.get() { end_rename(true); if window_pid(GetForegroundWindow()) != GetCurrentProcessId() { sidebar::lost_focus() } },
        _ => return DefWindowProcW(h, u, a, l),
    }
    LRESULT(0)
} }
fn begin_rename(at: Rect) { unsafe {
    let s = s();
    register(NAME, name_host);
    let (px, r) = (|v: f32| (v * s.scale.get()).round() as i32, window_rect(s.h.get()));
    let (w, h) = (px(at.right - at.left), px(at.bottom - at.top));
    let Ok(host) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, NAME, w!(""), WS_POPUP | WS_CLIPCHILDREN, r.left + px(at.left), r.top + px(at.top), w, h, Some(s.h.get()), None, Some(hinstance()), None) else { return };
    s.name_host.set(host);
    hide_from_capture(host);
    s.name_font.set(box_font(px(13.)));
    let e = make_box(host, split_ext(file_of(&s.path.borrow())).0, px(5.), px(3.), w - px(10.), h - px(6.), s.name_font.get(), 180, name_edit);
    s.name_edit.set(e);
    _ = ShowWindow(host, SW_SHOWNA);
    focus(e); select_all(e);
} }

// ---- opening and closing -----------------------------------------------------
/// `wait`: come back only once the file is let go of, so it can be renamed or deleted.
fn unload(keep: bool, wait: bool) {
    let s = s();
    end_rename(false);
    if !keep { s.resume.set(-1.) }
    TURN.fetch_add(1, SeqCst);
    s.eng.take();
    if let Some(m) = s.media.take() {
        m.dead.store(true, SeqCst);
        if wait { m.kill() } else { BUSY.fetch_add(1, SeqCst); std::thread::spawn(move || { { let _com = Com::mta(); m.kill(); drop(m) } BUSY.fetch_sub(1, SeqCst); }); }
    }
    if !keep {
        let (pic, size) = (s.pic.take(), s.size.take());
        if (s.image.get() || s.has_frame.get()) && let Some(p) = pic { *s.old.borrow_mut() = Some((p, size.0, size.1)) }
        s.vid.take(); s.has_frame.set(false); s.dur.set(0.);
    }
    for f in [&s.playing, &s.ended, &s.failed, &s.confirm] { f.set(false) }
    s.drag.set(Drag::No); s.m.active.set(0); s.path.borrow_mut().clear();
}
fn destroy(wait: bool) {
    let s = s();
    unload(false, wait);
    if let Some(p) = s.pacer.take() { p.stop.store(true, SeqCst); unsafe { _ = SetEvent(p.go()) } }
    s.old.take(); s.canvas.take();
    if let Some(c) = s.dev.take().and_then(|d| unsafe { d.GetImmediateContext() }.ok()) { unsafe { c.ClearState(); c.Flush() } }
    s.mt.take(); s.until.set(0); s.after.take(); s.m.reset();
}
pub fn path() -> String { s().path.borrow().clone() }
/// Lets go of the file but keeps the picture up until it is opened again.
pub fn release(p: &str) {
    let s = s();
    if s.h.get().is_invalid() || p != *s.path.borrow() { return }
    let at = match eng() { Some(e) if !s.failed.get() => if s.ended.get() { s.dur.get() } else { unsafe { e.GetCurrentTime() } }, _ => 0. };
    let play = s.playing.get();
    unload(true, true);
    s.resume.set(at); s.resume_play.set(play);
}
/// After `release`: what opens next is something else.
pub fn move_on() { s().resume.set(-1.) }
/// Closes `p`, or whatever is open if it is empty; true if it was.
pub fn close(p: &str) -> bool {
    let s = s();
    if s.h.get().is_invalid() || (!p.is_empty() && p != *s.path.borrow()) { return false }
    let h = s.h.take();
    destroy(!p.is_empty());
    unsafe { _ = DestroyWindow(h) }
    sidebar::refresh();
    true
}
pub fn key(k: VIRTUAL_KEY) -> bool {
    let s = s();
    if s.h.get().is_invalid() { return false }
    let left = k == VK_LEFT;
    let side = left || k == VK_RIGHT;
    if k == VK_ESCAPE { if s.confirm.replace(false) { refresh() } else { close(""); } return true }
    if side && (s.image.get() || unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0) { sidebar::step_media(if left { -1 } else { 1 }); return true }
    let (false, Some(e)) = (s.image.get(), eng()) else { return false };
    if k == VK_SPACE { play_pause(); return true }
    if side { seek(unsafe { e.GetCurrentTime() } + if left { -5. } else { 5. }, false) }
    side
}

// ---- drawing -----------------------------------------------------------------
fn fit(v: Rect, (mw, mh): (i32, i32)) -> Rect {
    if mw == 0 || mh == 0 { return v }
    let (a, mut w, mut h) = (mw as f32 / mh as f32, v.right - v.left, v.bottom - v.top);
    if w / h > a { w = h * a } else { h = w / a }
    let (x, y) = ((v.left + v.right - w) / 2., (v.top + v.bottom - h) / 2.);
    rc(x, y, x + w, y + h)
}
struct Ui { p: Paint, s: &'static State }
impl Ui {
    fn hit(&self, r: Rect) -> bool { self.s.m.over(&r) }
    fn click(&self, id: i32, r: Rect) -> bool { self.s.m.click(id, self.hit(r) && self.s.drag.get() == Drag::No) }
    fn text_button(&self, id: i32, t: &str, r: Rect, c: u32, hot: u32) -> bool { self.p.round(r, if self.hit(r) { hot } else { c }, 4.); self.p.text(t, r, 0xffffff, 14.5, CENTER); self.click(id, r) }
    fn small(&self, id: i32, x: f32, y: f32, i: Icon) -> bool {
        let r = rc(x - 17., y - 17., x + 17., y + 17.);
        let h = self.hit(r);
        if h { self.p.round(r, if i == Icon::Trash { 0x7a221c } else { 0x3a3a3a }, 4.) }
        self.p.icon(i, x, y, if h { 0xffffff } else { 0xc8c8c8 }, 1.15);
        self.click(id, r)
    }
    fn play_shape(&self, x: f32, y: f32, r: f32, pause: bool, c: u32) {
        if pause { self.p.round(rc(x - r * 0.62, y - r, x - r * 0.16, y + r), c, 1.); self.p.round(rc(x + r * 0.16, y - r, x + r * 0.62, y + r), c, 1.) }
        else { self.p.poly(&[(x - r * 0.6, y - r), (x + r, y), (x - r * 0.6, y + r)], c) }
    }
    /// A line from `a` to `b` that is filled up to `at`, with a handle.
    fn bar(&self, a: f32, b: f32, y: f32, at: f32, r: f32) { self.p.round(rc(a, y - 1.5, b, y + 1.5), 0x555555, 1.5); self.p.round(rc(a, y - 1.5, at, y + 1.5), accent(), 1.5); self.p.dot(at, y, r, accent(), 1.) }

    fn frame(&self) {
        let (s, p, m) = (self.s, &self.p, &self.s.m);
        let (x, r) = (24., s.w.get() - 24.);
        m.hand.set(false);
        p.clear(0x1a1a1a, 1.);
        let path = path();
        let shown = || s.pic.borrow().is_some() && (s.image.get() || s.has_frame.get());
        // Title
        p.text(&s.title.borrow(), rc(x, 12., r - 240., 38.), 0xf6f6f6, 17., BOLD);
        p.text(file_of(&path), rc(x, 38., r - 270., 60.), 0xa0a0a0, 13., PLAIN);
        let px = (r - 266.).min(x + text_width(file_of(&path), 13.) + 5.);
        let pen = rc(px, 37., px + 26., 61.);
        if s.name_host.get().is_invalid() {
            let h = self.hit(pen);
            if h { p.round(pen, 0x3a3a3a, 4.) }
            p.icon(Icon::Pencil, px + 13., 49., if h { 0xffffff } else { 0xb0b0b0 }, 0.95);
            if self.click(12, pen) { let at = rc(x - 6., 37., (r - 240.).min((x + 340.).max(px + 40.)), 61.); after(move || begin_rename(at)) }
        }
        p.text(&s.info.borrow(), rc(r - 240., 38., r, 60.), 0xa0a0a0, 13., RIGHT);
        let cross = rc(r - 22., 8., r + 10., 36.);
        let c = if self.hit(cross) { 0xffffff } else { 0xa0a0a0 };
        p.line(r - 12., 17., r - 1., 28., c, 1.6); p.line(r - 1., 17., r - 12., 28., c, 1.6);
        if self.click(1, cross) { after(|| { close(""); }) }
        if m.pressed.get() && s.drag.get() == Drag::No && self.hit(rc(0., 0., s.w.get(), 66.)) && !self.hit(cross) && !self.hit(pen) { s.drag.set(Drag::Move); s.grab.set(((m.x.get() * s.scale.get()) as i32, (m.y.get() * s.scale.get()) as i32)) }
        if s.drag.get() == Drag::Move && m.released.get() { s.drag.set(Drag::No) }
        // Picture
        let v = rc(x, 70., x + s.vw.get(), 70. + s.vh.get());
        let (cx, cy, over) = ((v.left + v.right) / 2., (v.top + v.bottom) / 2., self.hit(v));
        p.rect(v, 0);
        if s.failed.get() || shown() { s.old.take(); } else if let Some((b, w, h)) = &*s.old.borrow() { p.bitmap(b, fit(v, (*w, *h)), 1., None) }
        if shown() && let Some(b) = &*s.pic.borrow() { p.bitmap(b, fit(v, s.size.get()), if s.confirm.get() { 0.2 } else { 1. }, None) }
        // Previous and next. Out of the way while a clip plays, unless the mouse is over it.
        let mut on_arrow = false;
        if !s.confirm.get() && (!s.playing.get() || over) && s.drag.get() == Drag::No { for step in [-1isize, 1] {
            if !sidebar::has_beside(&path, step) { continue }
            let ax = if step < 0 { v.left + 34. } else { v.right - 34. };
            let b = rc(ax - 24., cy - 24., ax + 24., cy + 24.);
            let (h, d) = (self.hit(b), 3. * step as f32);
            on_arrow |= h;
            p.dot(ax, cy, 19., if h { 0x303030 } else { 0x101010 }, 0.85);
            p.path(&[(ax - d, cy - 6.), (ax + d, cy), (ax - d, cy + 6.)], if h { accent() } else { 0xf0f0f0 }, 2.);
            if self.click(if step < 0 { 13 } else { 14 }, b) { after(move || sidebar::step_media(step)) }
        } }
        if s.failed.get() {
            p.text(if s.image.get() { "This picture can't be opened." } else { "This video can't be played here. Its codec may not be installed." }, rc(v.left, cy - 46., v.right, cy - 18.), 0xd8d8d8, 15., CENTER);
            if self.text_button(2, "Open in default app", rc(cx - 90., cy, cx + 90., cy + 36.), 0x343434, 0x4a4a4a) { let p = path.clone(); after(move || sidebar::show_media(&p, false)) }
        } else if s.confirm.get() {
            p.text("Delete this file?", rc(v.left, cy - 100., v.right, cy - 70.), 0xf0f0f0, 17., Style { align: 1, ..BOLD });
            let at = |y: f32| rc(cx - 110., cy + y, cx + 110., cy + y + 36.);
            if self.text_button(5, "Cancel", at(-56.), 0x343434, 0x4a4a4a) { s.confirm.set(false) }
            if self.text_button(3, "Move to Recycle Bin", at(-12.), 0x343434, 0x4a4a4a) { let p = path.clone(); after(move || sidebar::remove(&p, true)) }
            if self.text_button(4, "Delete permanently", at(32.), 0x8f2a23, RED) { let p = path.clone(); after(move || sidebar::remove(&p, false)) }
        } else if !s.image.get() {
            if !s.playing.get() && s.has_frame.get() { p.dot(cx, cy, 38., 0x101010, 0.82); self.play_shape(cx, cy, 14., false, if over && !on_arrow { accent() } else { 0xffffff }) }
            if !on_arrow && self.click(6, v) { after(play_pause) }
        }
        // Controls
        let y = v.bottom + 32.;
        if !s.image.get() && !s.failed.get() {
            let pb = rc(x, y - 16., x + 32., y + 16.);
            self.play_shape(x + 12., y, 8., s.playing.get(), if self.hit(pb) { accent() } else { 0xf0f0f0 });
            if self.click(7, pb) { after(play_pause) }
            let (x0, x1, dur) = (x + 48., r - 390., s.dur.get());
            let mut now = s.now.get();
            if s.drag.get() == Drag::Seek { now = s.drag_val.get() } else if s.resume.get() > 0. { now = s.resume.get() } else if s.ended.get() || dur - now < 0.1 { now = dur }
            let tr = rc(x0 - 8., y - 14., x1 + 8., y + 14.);
            let hot = self.hit(tr) || s.drag.get() == Drag::Seek;
            if hot && s.drag.get() != Drag::Volume { m.hand.set(true) }
            if self.hit(tr) && m.pressed.get() && dur > 0. { s.drag.set(Drag::Seek) }
            if s.drag.get() == Drag::Seek {
                let t = ((m.x.get() - x0) / (x1 - x0)).clamp(0., 1.) as f64 * dur;
                if m.released.get() { s.drag.set(Drag::No); seek(t, false) } else if t != s.drag_val.get() && s.eng.borrow().is_some() && !s.seeking.get() { seek(t, true) }
                now = t;
                s.drag_val.set(t);
            }
            let k = if dur > 0. { (now / dur).clamp(0., 1.) as f32 } else { 0. };
            self.bar(x0, x1, y, x0 + k * (x1 - x0), if hot { 7.5 } else { 6. });
            p.text(&format!("{} / {}", clock(now), clock(dur)), rc(x1 + 14., y - 14., x1 + 130., y + 14.), 0xc8c8c8, 13.5, CENTER);
            // Volume of this viewer only
            let (mut vol, a) = (settings().preview_volume, x1 + 180.);
            let b = a + 80.;
            if s.drag.get() == Drag::Volume { vol = s.drag_val.get() as i32 }
            if self.small(8, a - 28., y, if s.muted.get() || vol == 0 { Icon::Muted } else { Icon::Sound }) { s.muted.set(!s.muted.get()); set_volume(vol) }
            if self.hit(rc(a - 8., y - 14., b + 8., y + 14.)) && s.drag.get() == Drag::No { m.hand.set(true); if m.pressed.get() { s.drag.set(Drag::Volume) } }
            if s.drag.get() == Drag::Volume {
                vol = (((m.x.get() - a) / (b - a)).clamp(0., 1.) * 100.).round() as i32;
                s.drag_val.set(vol as f64); s.muted.set(false); set_volume(vol);
                if m.released.get() { s.drag.set(Drag::No); after(move || { let mut s = (*settings()).clone(); s.preview_volume = vol; app::apply(s) }) }
            }
            self.bar(a, b, y, a + (b - a) * if s.muted.get() { 0. } else { vol as f32 / 100. }, 6.);
        }
        if s.image.get() && !s.failed.get() && self.small(15, r - 129., y, if app::copied(&path) { Icon::Check } else { Icon::Copy }) { let p = path.clone(); after(move || app::copy_screenshot(&p)) }
        if self.small(9, r - 91., y, Icon::Trash) { s.confirm.set(!s.confirm.get()); if s.confirm.get() && s.playing.get() { play_pause() } }
        if self.small(10, r - 53., y, Icon::Open) { let p = path.clone(); after(move || sidebar::show_media(&p, false)) }
        if self.small(11, r - 15., y, Icon::Folder) { after(move || sidebar::show_media(&path, true)) }
        p.frame(rc(0.5, 0.5, s.w.get() - 0.5, s.ht.get() - 0.5), 0x3a3a3a, 1.);
    }
}
fn render() { unsafe {
    let s = s();
    let Some(mt) = s.mt.borrow().clone() else { return };
    if s.h.get().is_invalid() || s.canvas.borrow().is_none() { return }
    let e = eng();
    s.now.set(e.as_ref().map_or(0., |e| e.GetCurrentTime()));
    s.seeking.set(e.is_some_and(|e| e.IsSeeking().as_bool()));
    s.drawing.set(true);
    mt.Enter();
    let r = s.canvas.borrow().as_ref().map_or(Ok(()), |c| { let p = Paint::new(&c.rt)?; c.rt.BeginDraw(); Ui { p, s }.frame(); c.rt.EndDraw(None, None)?; c.show(0.) });
    mt.Leave();
    s.drawing.set(false);
    for f in s.queued.take() { f() }
    s.m.drawn();
    if let Err(e) = r { log!("preview: draw failed {}", Hr(&e)); close(""); return }
    let f = s.after.take();
    if let Some(f) = f { f(); refresh() }
} }
/// Copies the current video frame, scaled to the size it is shown at.
fn fetch() { unsafe {
    let s = s();
    let Some(e) = eng() else { return };
    if s.size.get().0 == 0 { return }
    // Its "no new frame" is a success code, which the wrapper can't tell apart. Ticks are what let a seek finish, so they go on while the old picture is still up.
    let (base, mut ts): (&IMFMediaEngine, i64) = (&e, 0);
    if (Interface::vtable(base).OnVideoStreamTick)(Interface::as_raw(base), &mut ts) != S_OK || s.resume.get() > 0. { return }
    if s.vid.borrow().is_none() {
        let (f, k) = (fit(rc(0., 0., s.vw.get(), s.vh.get()), s.size.get()), s.scale.get());
        let px = |v: f32| ((v * k).round() as i32).max(2);
        let made = (|| {
            let (dev, c) = (s.dev.borrow(), s.canvas.borrow());
            let (dev, c) = (dev.as_ref().ok_or(E_POINTER)?, c.as_ref().ok_or(E_POINTER)?);
            let t = crate::gpu::made(|o| dev.CreateTexture2D(&crate::gpu::texture_desc(DXGI_FORMAT_B8G8R8A8_UNORM, px(f.right - f.left), px(f.bottom - f.top), D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE), None, o))?;
            let mut b = None;
            c.rt.CreateSharedBitmap(&IDXGISurface::IID, t.cast::<IDXGISurface>()?.as_raw(), Some(&bitmap_properties(k)), &mut b)?;
            Ok::<_, Error>((t, b))
        })();
        let Ok((t, b)) = made else { return };
        *s.vid.borrow_mut() = Some(t); *s.pic.borrow_mut() = b;
    }
    let Some(t) = s.vid.borrow().clone() else { return };
    let mut d = D3D11_TEXTURE2D_DESC::default();
    t.GetDesc(&mut d);
    if e.TransferVideoFrame(&t, None, &RECT { left: 0, top: 0, right: d.Width as i32, bottom: d.Height as i32 }, Some(&MFARGB { rgbAlpha: 255, ..Default::default() })).is_ok() && !s.has_frame.replace(true) { log!("preview: first frame") }
    render();
} }
fn show_info() {
    let (s, n) = (s(), s().bytes.get());
    let b = if n >= 1073741824. { format!("{:.2} GB", n / 1073741824.) } else { format!("{:.1} MB", n / 1048576.) };
    let (w, h) = s.size.get();
    *s.info.borrow_mut() = if n == 0. { String::new() } else if w != 0 { format!("{w} × {h}   |   {b}") } else { b };
}

// ---- window ------------------------------------------------------------------
fn move_to(x: i32, y: i32) { unsafe {
    // The middle of the top strip always stays on a screen, so there is something left to grab.
    let s = s();
    let r = window_rect(s.h.get());
    let (hw, hh) = ((r.right - r.left) / 2, (33. * s.scale.get()) as i32);
    let m = crate::games::monitor_info(MonitorFromPoint(POINT { x: x + hw, y: y + hh }, MONITOR_DEFAULTTONEAREST)).rcMonitor;
    let (x, y) = ((x + hw).max(m.left).min(m.right) - hw, (y + hh).max(m.top + hh).min(m.bottom - hh) - hh);
    s.moved.set(Some((x, y, s.mon.get())));
    _ = SetWindowPos(s.h.get(), None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
} }
/// Takes over what the worker prepared.
fn adopt() {
    let s = s();
    if s.eng.borrow().is_some() { return }
    let Some(m) = s.media.borrow().clone() else { return };
    let o = lock(&m.m);
    *s.eng.borrow_mut() = o.eng.clone();
    s.bytes.set(o.size);
    show_info();
    if o.failed { s.failed.set(true); s.resume.set(-1.) }
}
struct Still { img: Option<Image>, size: (i32, i32), bytes: f64 }
fn engine_event(e: i32) {
    let s = s();
    adopt(); // the engine can report in before the worker does
    let Some(m) = eng() else { return };
    match MF_MEDIA_ENGINE_EVENT(e) {
        MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA => {
            let (mut x, mut y) = (0, 0);
            unsafe { _ = m.GetNativeVideoSize(Some(&mut x), Some(&mut y)) };
            s.size.set((x as i32, y as i32));
            let d = unsafe { m.GetDuration() };
            s.dur.set(if d > 0. && d < 1e7 { d } else { 0. });
            show_info();
            if s.resume.get() > 0. { seek(s.resume.get(), false) } else { if s.resume.get() == 0. && s.resume_play.get() { play_pause() } s.resume.set(-1.) }
        }
        MF_MEDIA_ENGINE_EVENT_SEEKED => if s.resume.get() > 0. { s.resume.set(-1.); if s.resume_play.get() { play_pause() } } else { sync(); },
        MF_MEDIA_ENGINE_EVENT_ENDED => { sync(); }
        MF_MEDIA_ENGINE_EVENT_ERROR => { s.failed.set(true); s.playing.set(false); s.resume.set(-1.) }
        MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY | MF_MEDIA_ENGINE_EVENT_LOADEDDATA => {}
        _ => if !sync() { return }, // it tells the time a few times a second while it plays
    }
    wake(500); refresh();
}
unsafe extern "system" fn proc(h: HWND, u: u32, a: WPARAM, l: LPARAM) -> LRESULT { unsafe {
    let s = s();
    if h != s.h.get() { if u == WM_IMAGE { drop(Box::from_raw(l.0 as *mut Still)) } return DefWindowProcW(h, u, a, l) }
    let current = |t: isize| t as i32 == TURN.load(SeqCst);
    match u {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => { _ = ValidateRect(Some(h), None); render() }
        WM_TICK => {
            if let Some(p) = &*s.pacer.borrow() { p.queued.store(false, SeqCst); if !s.playing.get() && now() > s.until.get() { _ = ResetEvent(p.go()) } }
            fetch()
        }
        WM_READY => if current(a.0 as isize) { adopt(); wake(3000); refresh() },
        WM_ENGINE => if current(l.0) { engine_event(a.0 as i32) },
        WM_IMAGE => {
            let m = Box::from_raw(l.0 as *mut Still);
            if !current(a.0 as isize) { return LRESULT(0) }
            s.size.set(m.size); s.bytes.set(m.bytes);
            show_info();
            let b = match (&m.img, &*s.canvas.borrow()) { (Some(i), Some(c)) => make_bitmap(&c.rt, i), _ => None };
            s.failed.set(b.is_none());
            *s.pic.borrow_mut() = b;
            refresh();
        }
        WM_MOUSEMOVE => {
            if s.drag.get() == Drag::Move { let p = mouse_at(l); let mut p = POINT { x: p.0, y: p.1 }; _ = ClientToScreen(h, &mut p); move_to(p.x - s.grab.get().0, p.y - s.grab.get().1); return LRESULT(0) }
            track_leave(h); s.m.at(l, s.scale.get()); refresh();
        }
        WM_MOUSELEAVE => if !s.m.down.get() && !app::testing() { s.m.away(); refresh() },
        WM_LBUTTONDOWN => { end_rename(true); sidebar::take_focus(); s.m.at(l, s.scale.get()); s.m.down.set(true); s.m.pressed.set(true); SetCapture(h); render() }
        WM_LBUTTONUP => { s.m.down.set(false); s.m.released.set(true); _ = ReleaseCapture(); render() }
        WM_SETCURSOR => { set_cursor(s.m.hand.get()); return LRESULT(1) }
        WM_DESTROY => { s.h.take(); destroy(false) } // the overlay went away and took us along
        _ => return DefWindowProcW(h, u, a, l),
    }
    LRESULT(0)
} }

fn create(owner: HWND, mon: RECT, scale: f32, left: f32) -> bool { unsafe {
    let s = s();
    register(PREVIEW, proc);
    // About three quarters of the size NVIDIA's viewer takes up.
    let (aw, ah) = ((mon.right - mon.left) as f32 / scale - left, (mon.bottom - mon.top) as f32 / scale);
    let vw = (aw * 0.62).min(aw - 96.).min((ah - 200.) * 16. / 9.).max(500.).floor();
    let vh = (vw * 9. / 16.).floor();
    s.mon.set(mon); s.scale.set(scale); s.vw.set(vw); s.vh.set(vh); s.w.set(vw + 48.); s.ht.set(vh + 134.);
    let (w, h) = ((s.w.get() * scale) as i32, (s.ht.get() * scale) as i32);
    prewarm();
    let Some(warm) = s.warm.borrow().clone() else { return false };
    let dev = { let mut d = lock(&warm); if d.0.as_ref().is_none_or(|d| d.GetDeviceRemovedReason().is_err()) { d.0 = make_device() } d.0.clone() };
    let Some(dev) = dev else { return false };
    let Ok(mt) = dev.GetImmediateContext().and_then(|c| c.cast::<ID3D11Multithread>()) else { return false };
    let mut at = (mon.left + ((left + 24.) * scale) as i32, mon.top + (mon.bottom - mon.top - h) / 2);
    if let Some((x, y, m)) = s.moved.get() && m == mon { at = (x, y) }
    let Ok(win) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, PREVIEW, w!("simple clips viewer"), WS_POPUP, at.0, at.1, w, h, Some(owner), None, Some(hinstance()), None) else { return false };
    s.h.set(win);
    match Canvas::new(&dev, win, w, h, scale) { Ok(c) => *s.canvas.borrow_mut() = Some(c), Err(e) => { log!("preview: setup failed {}", Hr(&e)); close(""); return false } }
    *s.dev.borrow_mut() = Some(dev); *s.mt.borrow_mut() = Some(mt);
    let round = DWMWCP_ROUND;
    _ = DwmSetWindowAttribute(win, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
    hide_from_capture(win);
    let Ok(go) = CreateEventW(None, true, false, None) else { close(""); return false };
    let p = Arc::new(Pacer { stop: AtomicBool::new(false), queued: AtomicBool::new(false), go: go.0 as isize });
    *s.pacer.borrow_mut() = Some(p.clone());
    let win = win.0 as isize;
    std::thread::spawn(move || loop {
        WaitForSingleObject(p.go(), INFINITE);
        if p.stop.load(SeqCst) { break }
        if DwmFlush().is_err() { sleep(8) }
        if !p.queued.swap(true, SeqCst) { post(HWND(win as _), WM_TICK, 0, 0); }
    });
    true
} }
/// `left`: where the overlay ends.
pub fn open(owner: HWND, mon: RECT, scale: f32, left: f32, path: &str, title: &str, image: bool) -> bool {
    let s = s();
    if !s.h.get().is_invalid() { if *s.path.borrow() == path { return true } let keep = s.path.borrow().is_empty() && s.resume.get() >= 0.; unload(keep, false) }
    else if !create(owner, mon, scale, left) { return false }
    s.owner.set(owner); *s.path.borrow_mut() = path.into(); *s.title.borrow_mut() = title.into(); s.image.set(image); s.bytes.set(0.);
    if image { s.resume.set(-1.) }
    show_info();
    let (turn, h, path) = (TURN.load(SeqCst), s.h.get().0 as isize, path.to_string());
    if image {
        let (mw, mh) = ((s.vw.get() * scale) as i32, (s.vh.get() * scale) as i32);
        std::thread::spawn(move || {
            let _com = Com::mta();
            if turn != TURN.load(SeqCst) { return }
            let size = image_size(&path);
            let m = Still { img: size.and_then(|_| read_image(&path, mw, mh)), size: size.unwrap_or_default(), bytes: file_size(&path) };
            post_box(HWND(h as _), WM_IMAGE, turn as usize, Box::new(m));
        });
    } else {
        let (v, muted, m) = (settings().preview_volume as f64 / 100., s.muted.get(), Arc::new(Media::default()));
        *s.media.borrow_mut() = Some(m.clone());
        let Some(dev) = s.dev.borrow().clone() else { return false };
        let dev = Any::new(dev);
        BUSY.fetch_add(1, SeqCst);
        std::thread::spawn(move || {
            {
                let (_com, dev) = (Com::mta(), dev.take());
                {
                    let mut o = lock(&m.m);
                    if let Err(e) = m.open(&mut o, &path, &dev, Notify { h, turn }, v * v, muted) { o.failed = true; if !m.dead.load(SeqCst) { log!("preview: can't open {}", Hr(&e)) } }
                }
                if m.dead.load(SeqCst) { m.kill() } else { post(HWND(h as _), WM_READY, turn as usize, 0); }
                drop(m);
            }
            BUSY.fetch_sub(1, SeqCst);
        });
    }
    render();
    if !s.h.get().is_invalid() && !unsafe { IsWindowVisible(s.h.get()) }.as_bool() { unsafe { _ = ShowWindow(s.h.get(), SW_SHOWNA) } }
    sidebar::refresh();
    true
}
