//! NVIDIA-style notifications: right edge, accent bar, click-through, never takes focus.
//! They appear and disappear at once, or slide in from the edge when animations are on.
use crate::common::*;
use crate::gfx::*;
use crate::log;
use crate::settings::settings;
use crate::sound::{self, Sound};
use std::cell::RefCell;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

#[derive(Clone, Copy, PartialEq)]
pub enum Sign { On, Off, Saving, Mic, MicOff, Warn, Rec }
pub struct Toast { text: String, sub: String, sign: Sign, thumb: Image, sound: Option<Sound> }
impl Toast {
    pub fn new(sign: Sign, text: impl Into<String>) -> Self { Self { text: text.into(), sub: String::new(), sign, thumb: Image::default(), sound: None } }
    pub fn sub(mut self, s: impl Into<String>) -> Self { self.sub = s.into(); self }
    pub fn thumb(mut self, t: Image) -> Self { self.thumb = t; self }
    /// For something that was asked for and worked.
    pub fn sound(mut self, k: Sound) -> Self { self.sound = Some(k); self }
    /// From any thread.
    pub fn post(self) { post_box(main_window(), WM_APP_TOAST, 0, Box::new(self)) }
}

/// The picture of the notification that is up.
struct Drawn { dc: HDC, bmp: HBITMAP }
impl Drop for Drawn { fn drop(&mut self) { unsafe { _ = DeleteDC(self.dc); _ = DeleteObject(self.bmp.into()) } } }
#[derive(Default)]
struct State { h: HWND, drawn: Option<Drawn>, /** 0 = off screen, 1 = fully in */ open: f32, t0: i64, leaving: bool, size: (i32, i32), mon: RECT, scale: f32 }
thread_local! { static STATE: &'static RefCell<State> = Box::leak(Box::default()) }

const W: f32 = 400.;
const H: f32 = 120.;
fn draw(m: &Toast, w: i32, h: i32, scale: f32) -> Result<Drawn> { unsafe {
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let (dc, mut bits) = (CreateCompatibleDC(None), std::ptr::null_mut());
    let d = Drawn { dc, bmp: CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0)? };
    SelectObject(dc, d.bmp.into());
    let rt = d2d().CreateDCRenderTarget(&target_properties(D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ALPHA_MODE_PREMULTIPLIED, scale))?;
    rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
    rt.BeginDraw();
    let p = Paint::new(&rt)?;
    p.clear(0, 0.5);
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    p.rect(rc(0., 0., 6., H), accent());
    let mut tx = 142.;
    if let Some(b) = make_bitmap(&rt, &m.thumb) {
        let (iw, ih) = (m.thumb.w as f32, m.thumb.h as f32);
        let tw = (72. * iw / ih).min(128.);
        let th = tw * ih / iw;
        p.bitmap(&b, rc(22., (H - th) / 2., 22. + tw, (H + th) / 2.), 1., None);
        tx = 22. + tw + 18.;
    } else { match m.sign {
        Sign::Mic => p.mic_icon(74., H / 2., 24., accent(), false),
        Sign::MicOff => p.mic_icon(74., H / 2., 24., 0xb4b4b4, true),
        Sign::Warn => { p.ring(74., H / 2., 22., RED, 3.5); p.round(rc(72.2, 47., 75.8, 63.), RED, 1.5); p.round(rc(72.2, 67., 75.8, 71.), RED, 1.5) }
        Sign::Rec => { p.ring(74., H / 2., 22., accent(), 3.5); p.dot(74., H / 2., 12., RED, 1.) }
        s => p.replay_icon(74., H / 2., 25., if s == Sign::Off { 0xb4b4b4 } else { accent() }),
    } }
    let key = settings().hk_sidebar;
    let hint = if key != 0 { format!("{} for Overlay", crate::sidebar::hotkey_text(key)) } else { String::new() };
    for (d, a, b) in [(1., 0, 0), (0., 0xffffff, 0xdcdcdc)] { // a soft shadow keeps the text readable over bright scenes
        let at = |t: f32, b: f32| rc(tx + d, t + d, W - 14. + d, b + d);
        if m.sub.is_empty() { p.text(&m.text, at(0., H), a, 19., Style { wrap: m.sign == Sign::Warn, ..PLAIN }) }
        else { p.text(&m.text, at(30., 60.), a, 18., PLAIN); p.text(&m.sub, at(58., 96.), b, 13., WRAP) }
        if !hint.is_empty() { p.text(&hint, at(97., 113.), if d > 0. { 0 } else { 0xa8a8a8 }, 11., PLAIN) }
    }
    rt.EndDraw(None, None)?;
    Ok(d)
} }
impl State {
    fn present(&self) {
        let Some(d) = &self.drawn else { return };
        let w = ((self.size.0 as f32 * self.open).round() as i32).max(1);
        let at = POINT { x: self.mon.right - w, y: self.mon.top + (140. * self.scale) as i32 };
        let bf = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        unsafe { _ = UpdateLayeredWindow(self.h, None, Some(&at), Some(&SIZE { cx: w, cy: self.size.1 }), Some(d.dc), Some(&POINT::default()), COLORREF(0), Some(&bf), ULW_ALPHA) };
    }
    fn timer(&mut self, id: usize) { unsafe {
        if id == 1 {
            _ = KillTimer(Some(self.h), 1);
            if settings().animations { self.leaving = true; self.t0 = now(); SetTimer(Some(self.h), 2, 10, None); return }
            self.open = 0.;
        } else {
            let k = ((now() - self.t0) as f32 / 1.8e6).min(1.);
            let e = 1. - (1. - k).powi(3);
            self.open = if self.leaving { 1. - e } else { e };
            if k >= 1. { _ = KillTimer(Some(self.h), 2) }
            if !self.leaving || k < 1. { return self.present() }
        }
        _ = ShowWindow(self.h, SW_HIDE);
        self.drawn = None;
        self.leaving = false;
    } }
}
unsafe extern "system" fn proc(h: HWND, u: u32, a: WPARAM, l: LPARAM) -> LRESULT {
    match u {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_TIMER => { STATE.with(|s| s.borrow_mut().timer(a.0)); LRESULT(0) }
        _ => unsafe { DefWindowProcW(h, u, a, l) },
    }
}
/// UI thread.
pub fn show(m: Box<Toast>) { STATE.with(|s| unsafe {
    let s = &mut *s.borrow_mut();
    if s.h.is_invalid() {
        register(TOAST, proc);
        let Ok(h) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, TOAST, w!(""), WS_POPUP, 0, 0, 1, 1, None, None, Some(hinstance()), None) else { return };
        s.h = h;
        hide_from_capture(h);
    }
    let (mon, r) = notice_monitor();
    s.mon = r;
    s.scale = scale_of(mon);
    let ms = match m.sign { Sign::Warn => 5500, Sign::Saving => 30000, _ if m.thumb.px.is_empty() => 2500, _ => 4000 };
    let slide = settings().animations && (s.open < 1. || s.leaving); // one that is already in just changes
    s.leaving = false; s.open = if slide { 0. } else { 1. }; s.t0 = now();
    if slide { SetTimer(Some(s.h), 2, 10, None); } else { _ = KillTimer(Some(s.h), 2) }
    s.size = ((W * s.scale) as i32, (H * s.scale) as i32);
    s.drawn = None;
    match draw(&m, s.size.0, s.size.1, s.scale) { Ok(d) => s.drawn = Some(d), Err(e) => log!("notification: {}", Hr(&e)) }
    s.present();
    _ = SetWindowPos(s.h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
    SetTimer(Some(s.h), 1, ms, None);
    if let Some(k) = m.sound { sound::play(k) }
    if screen_taken(mon) { log!("notification can't be seen: the game is in exclusive fullscreen") }
}) }
