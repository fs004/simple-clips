//! Direct2D helpers shared by the notifications, the overlay and the viewer. UI thread only.
use crate::app;
use crate::common::*;
use crate::log;
use crate::settings::settings;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;
use windows_numerics::Vector2;

pub const RED: u32 = 0xf0483e;

// ---- the accent colour ---------------------------------------------------------
static ACCENT: AtomicU32 = AtomicU32::new(0xffb020);
/// `a` parts of `over` on `under`.
pub fn mix(under: u32, over: u32, a: f32) -> u32 { [16, 8, 0].iter().fold(0, |c, s| { let k = |c: u32| (c >> s & 255) as f32; c | ((k(under) + (k(over) - k(under)) * a).round() as u32) << s }) }
fn luminance(c: u32) -> f32 { let k = |s: u32| { let v = (c >> s & 255) as f32 / 255.; if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) } }; 0.2126 * k(16) + 0.7152 * k(8) + 0.0722 * k(0) }
/// Dark colours are lightened as far as it takes to read them on our dark background.
pub fn readable(c: u32) -> u32 { (0..=20).map(|i| mix(c, 0xffffff, i as f32 * 0.05)).find(|c| luminance(*c) >= 0.155).unwrap_or(0xffffff) }
pub fn set_accent(c: u32) { ACCENT.store(readable(c), Relaxed) }
pub fn accent() -> u32 { ACCENT.load(Relaxed) }
pub fn accent_dim() -> u32 { mix(0, accent(), 0.43) }
pub fn accent_hot() -> u32 { mix(accent(), 0xffffff, 0.26) }
/// A background with a touch of it.
pub fn accent_over(under: u32, a: f32) -> u32 { mix(under, accent(), a) }
/// For text and marks on top of it.
pub fn on_accent() -> u32 { if luminance(accent()) > 0.18 { 0x0a0a0a } else { 0xffffff } }
/// Hue 0..6, saturation and brightness 0..1.
pub fn from_hsv((h, s, v): (f32, f32, f32)) -> u32 { [5f32, 3., 1.].iter().fold(0, |c, n| { let k = (n + h) % 6.; c << 8 | ((v - v * s * k.min(4. - k).clamp(0., 1.)) * 255.).round() as u32 }) }
pub fn to_hsv(c: u32) -> (f32, f32, f32) {
    let (r, g, b) = ((c >> 16 & 255) as f32, (c >> 8 & 255) as f32, (c & 255) as f32);
    let (hi, d) = (r.max(g).max(b), r.max(g).max(b) - r.min(g).min(b));
    let h = if d == 0. { 0. } else if hi == r { ((g - b) / d).rem_euclid(6.) } else if hi == g { (b - r) / d + 2. } else { (r - g) / d + 4. };
    (h, if hi == 0. { 0. } else { d / hi }, hi / 255.)
}

pub type Rect = D2D_RECT_F;
pub fn rc(left: f32, top: f32, right: f32, bottom: f32) -> Rect { Rect { left, top, right, bottom } }
pub trait RectExt { fn has(&self, x: f32, y: f32) -> bool; fn inset(&self, d: f32) -> Rect; }
impl RectExt for Rect {
    fn has(&self, x: f32, y: f32) -> bool { x >= self.left && x < self.right && y >= self.top && y < self.bottom }
    fn inset(&self, d: f32) -> Rect { rc(self.left + d, self.top + d, self.right - d, self.bottom - d) }
}
pub fn pt(x: f32, y: f32) -> Vector2 { Vector2 { x, y } }
pub fn rgb(c: u32, a: f32) -> D2D1_COLOR_F { let k = |s: u32| ((c >> s) & 255u32) as f32 / 255.; D2D1_COLOR_F { r: k(16), g: k(8), b: k(0), a } }

/// Things made once and kept for as long as the program runs.
macro_rules! keep { ($v:vis $name:ident: $t:ty = $e:expr) => { $v fn $name() -> &'static $t { thread_local! { static V: &'static $t = Box::leak(Box::new($e)) } V.with(|v| *v) } } }
pub(crate) use keep;
keep!(pub d2d: ID2D1Factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.expect("Direct2D"));
keep!(dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.expect("DirectWrite"));
keep!(round_ends: ID2D1StrokeStyle = unsafe { d2d().CreateStrokeStyle(&D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, dashCap: D2D1_CAP_STYLE_ROUND, lineJoin: D2D1_LINE_JOIN_ROUND, miterLimit: 10., ..Default::default() }, None) }.expect("stroke"));

/// How to set a line of text.
#[derive(Clone, Copy, Default)]
pub struct Style { pub bold: bool, /** 0 left, 1 centre, 2 right */ pub align: u8, pub wrap: bool, /** Against the top instead of centred */ pub top: bool }
pub const PLAIN: Style = Style { bold: false, align: 0, wrap: false, top: false };
pub const BOLD: Style = Style { bold: true, ..PLAIN };
pub const CENTER: Style = Style { align: 1, ..PLAIN };
pub const RIGHT: Style = Style { align: 2, ..PLAIN };
pub const WRAP: Style = Style { wrap: true, top: true, ..PLAIN };

fn font(size: f32, bold: bool, wrap: bool) -> IDWriteTextFormat {
    thread_local! { static ALL: &'static RefCell<HashMap<(i32, bool, bool), IDWriteTextFormat>> = Box::leak(Box::default()) }
    ALL.with(|m| m.borrow_mut().entry(((size * 10.) as i32, bold, wrap)).or_insert_with(|| unsafe {
        let f = dwrite().CreateTextFormat(w!("Segoe UI Variable Text"), None, if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL }, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("")).expect("font");
        _ = f.SetWordWrapping(if wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP });
        if !wrap && let Ok(dots) = dwrite().CreateEllipsisTrimmingSign(&f) { _ = f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() }, &dots) }
        f
    }).clone())
}
fn layout(s: &str, size: f32, bold: bool, width: f32, wrap: bool) -> DWRITE_TEXT_METRICS { unsafe {
    let f = font(size, bold, wrap);
    _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
    let mut m = DWRITE_TEXT_METRICS::default();
    if let Ok(l) = dwrite().CreateTextLayout(&wide(s), &f, width, 1000.) { _ = l.GetMetrics(&mut m) }
    m
} }
pub fn text_width(s: &str, size: f32) -> f32 { layout(s, size, false, 3000., false).widthIncludingTrailingWhitespace }
pub fn text_height(s: &str, size: f32, width: f32) -> f32 { layout(s, size, false, width, true).height }

#[derive(Clone, Copy, PartialEq)]
pub enum Icon { Trash, Pencil, Folder, Open, Sound, Muted, Gear, Cross, Restore, Copy, Check }

/// Draws on one target. Cheap to make: once per frame.
pub struct Paint { pub rt: ID2D1RenderTarget, br: ID2D1SolidColorBrush }
impl Paint {
    pub fn new(rt: &ID2D1RenderTarget) -> Result<Self> { Ok(Self { rt: rt.clone(), br: unsafe { rt.CreateSolidColorBrush(&rgb(0, 1.), None)? } }) }
    fn c(&self, c: u32, a: f32) -> &ID2D1SolidColorBrush { unsafe { self.br.SetColor(&rgb(c, a)) }; &self.br }
    pub fn clear(&self, c: u32, a: f32) { unsafe { self.rt.Clear(Some(&rgb(c, a))) } }
    pub fn rect(&self, r: Rect, c: u32) { unsafe { self.rt.FillRectangle(&r, self.c(c, 1.)) } }
    pub fn round(&self, r: Rect, c: u32, rad: f32) { self.fill(r, c, rad, 1.) }
    pub fn fill(&self, r: Rect, c: u32, rad: f32, a: f32) { unsafe { self.rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: rad, radiusY: rad }, self.c(c, a)) } }
    pub fn frame(&self, r: Rect, c: u32, w: f32) { unsafe { self.rt.DrawRectangle(&r, self.c(c, 1.), w, None) } }
    /// An outline just inside `r`.
    pub fn outline(&self, r: Rect, c: u32, rad: f32, w: f32, a: f32) { unsafe { self.rt.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r.inset(0.5), radiusX: rad, radiusY: rad }, self.c(c, a), w, None) } }
    pub fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: u32, w: f32) { unsafe { self.rt.DrawLine(pt(x0, y0), pt(x1, y1), self.c(c, 1.), w, None) } }
    /// Lines from point to point.
    pub fn path(&self, p: &[(f32, f32)], c: u32, w: f32) { for k in p.windows(2) { self.line(k[0].0, k[0].1, k[1].0, k[1].1, c, w) } }
    pub fn dot(&self, x: f32, y: f32, r: f32, c: u32, a: f32) { unsafe { self.rt.FillEllipse(&D2D1_ELLIPSE { point: pt(x, y), radiusX: r, radiusY: r }, self.c(c, a)) } }
    pub fn ring(&self, x: f32, y: f32, r: f32, c: u32, w: f32) { unsafe { self.rt.DrawEllipse(&D2D1_ELLIPSE { point: pt(x, y), radiusX: r, radiusY: r }, self.c(c, 1.), w, None) } }
    pub fn text(&self, s: &str, r: Rect, c: u32, size: f32, st: Style) { unsafe {
        let f = font(size, st.bold, st.wrap);
        _ = f.SetTextAlignment([DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_TRAILING][st.align as usize]);
        _ = f.SetParagraphAlignment(if st.top { DWRITE_PARAGRAPH_ALIGNMENT_NEAR } else { DWRITE_PARAGRAPH_ALIGNMENT_CENTER });
        self.rt.DrawText(&wide(s), &f, &r, self.c(c, 1.), D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    } }
    pub fn bitmap(&self, b: &ID2D1Bitmap, to: Rect, a: f32, from: Option<Rect>) { unsafe { self.rt.DrawBitmap(b, Some(&to), a, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, from.as_ref().map(|r| r as *const _)) } }
    /// Blends evenly spaced colours (and opacities) from left to right, or from top to bottom.
    pub fn gradient(&self, r: Rect, stops: &[(u32, f32)], down: bool, rad: f32) { unsafe {
        let last = (stops.len() - 1) as f32;
        let v: Vec<_> = stops.iter().enumerate().map(|(i, s)| D2D1_GRADIENT_STOP { position: i as f32 / last, color: rgb(s.0, s.1) }).collect();
        let Ok(c) = self.rt.CreateGradientStopCollection(&v, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) else { return };
        let at = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: pt(r.left, r.top), endPoint: if down { pt(r.left, r.bottom) } else { pt(r.right, r.top) } };
        if let Ok(b) = self.rt.CreateLinearGradientBrush(&at, None, &c) { self.rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: rad, radiusY: rad }, &b) }
    } }
    pub fn clip(&self, r: Rect) { unsafe { self.rt.PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_ALIASED) } }
    pub fn unclip(&self) { unsafe { self.rt.PopAxisAlignedClip() } }

    fn shape(f: impl FnOnce(&ID2D1GeometrySink)) -> Option<ID2D1PathGeometry> { unsafe { let g = d2d().CreatePathGeometry().ok()?; let s = g.Open().ok()?; f(&s); s.Close().ok()?; Some(g) } }
    pub fn poly(&self, p: &[(f32, f32)], c: u32) { unsafe {
        let g = Self::shape(|s| { s.BeginFigure(pt(p[0].0, p[0].1), D2D1_FIGURE_BEGIN_FILLED); for p in &p[1..] { s.AddLine(pt(p.0, p.1)) } s.EndFigure(D2D1_FIGURE_END_CLOSED) });
        if let Some(g) = g { self.rt.FillGeometry(&g, self.c(c, 1.), None) }
    } }
    /// The app icon. The same drawing as tools/make-icons.ps1.
    pub fn replay_icon(&self, x: f32, y: f32, r: f32, c: u32) { unsafe {
        let k = r / 62.;
        let at = |px: f32, py: f32| pt(x + px * k, y + (9. + py) * k);
        let g = Self::shape(|s| {
            s.BeginFigure(at(-44.3, -15.8), D2D1_FIGURE_BEGIN_HOLLOW);
            s.AddArc(&D2D1_ARC_SEGMENT { point: at(-22.4, -41.3), size: D2D_SIZE_F { width: 47. * k, height: 47. * k }, rotationAngle: 0., sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, arcSize: D2D1_ARC_SIZE_LARGE });
            s.EndFigure(D2D1_FIGURE_END_OPEN);
            s.BeginFigure(at(-8., -66.), D2D1_FIGURE_BEGIN_HOLLOW); s.AddLine(at(-23., -42.)); s.AddLine(at(3., -31.)); s.EndFigure(D2D1_FIGURE_END_OPEN);
        });
        if let Some(g) = g { self.rt.DrawGeometry(&g, self.c(c, 1.), 11. * k, round_ends()) }
        let play = Self::shape(|s| { s.BeginFigure(at(-10., -17.), D2D1_FIGURE_BEGIN_FILLED); s.AddLine(at(19., 0.)); s.AddLine(at(-10., 17.)); s.EndFigure(D2D1_FIGURE_END_CLOSED) });
        if let Some(g) = play { let b = self.c(c, 1.); self.rt.FillGeometry(&g, b, None); self.rt.DrawGeometry(&g, b, 8. * k, round_ends()) }
    } }
    pub fn mic_icon(&self, x: f32, y: f32, r: f32, c: u32, muted: bool) { unsafe {
        self.round(rc(x - r * 0.3, y - r * 0.95, x + r * 0.3, y + r * 0.25), c, r * 0.3);
        let g = Self::shape(|s| {
            s.BeginFigure(pt(x - r * 0.55, y - r * 0.05), D2D1_FIGURE_BEGIN_HOLLOW);
            s.AddArc(&D2D1_ARC_SEGMENT { point: pt(x + r * 0.55, y - r * 0.05), size: D2D_SIZE_F { width: r * 0.55, height: r * 0.55 }, rotationAngle: 0., sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, arcSize: D2D1_ARC_SIZE_SMALL });
            s.EndFigure(D2D1_FIGURE_END_OPEN);
        });
        if let Some(g) = g { self.rt.DrawGeometry(&g, self.c(c, 1.), r * 0.14, None) }
        self.line(x, y + r * 0.5, x, y + r * 0.9, c, r * 0.14);
        self.line(x - r * 0.35, y + r * 0.9, x + r * 0.35, y + r * 0.9, c, r * 0.14);
        if muted { let d = r * 0.85; self.line(x - d, y - d, x + d, y + d, 0x0b0b0b, r * 0.4); self.line(x - d, y - d, x + d, y + d, c, r * 0.15) }
    } }
    /// The small button beside a shortcut: clears the default, or brings it back once it is something else.
    pub fn key_button(&self, r: Rect, key: u32, usual: u32, hot: bool) {
        self.round(r, if hot { 0x454545 } else { 0x343434 }, 3.);
        self.icon(if key == usual { Icon::Cross } else { Icon::Restore }, (r.left + r.right) / 2., (r.top + r.bottom) / 2., if hot { 0xffffff } else { 0xb0b0b0 }, 1.);
    }
    pub fn icon(&self, kind: Icon, x: f32, y: f32, c: u32, k: f32) {
        let lines = |l: &[[f32; 5]]| for l in l { self.line(x + l[0] * k, y + l[1] * k, x + l[2] * k, y + l[3] * k, c, l[4] * k) };
        let poly = |p: &[(f32, f32)]| self.poly(&p.iter().map(|p| (x + p.0 * k, y + p.1 * k)).collect::<Vec<_>>(), c);
        let bx = |a: f32, b: f32, d: f32, e: f32| self.round(rc(x + a * k, y + b * k, x + d * k, y + e * k), c, k);
        match kind {
            Icon::Trash => lines(&[[-6., -4.5, 6., -4.5, 1.5], [-2., -6.8, 2., -6.8, 1.5], [-4.6, -4., -3.8, 6.5, 1.4], [4.6, -4., 3.8, 6.5, 1.4], [-4.2, 6.5, 4.2, 6.5, 1.4], [-1.4, -2., -1.2, 4.2, 1.1], [1.4, -2., 1.2, 4.2, 1.1]]),
            Icon::Pencil => { lines(&[[-3.2, 3.2, 3.4, -3.4, 3.6], [4.5, -4.5, 5.6, -5.6, 3.6]]); poly(&[(-6.8, 6.8), (-5.2, 2.6), (-2.6, 5.2)]) }
            Icon::Folder => { bx(-7., -6., 0., -2.); bx(-7., -4., 7., 6.) }
            Icon::Open => lines(&[[-1., -5.5, -6., -5.5, 1.5], [-5.5, -6., -5.5, 6., 1.5], [-6., 5.5, 6., 5.5, 1.5], [5.5, 6., 5.5, 1., 1.5], [-0.5, 0.5, 5.5, -5.5, 1.5], [1.8, -6., 6.4, -6., 1.5], [6., -6.4, 6., -1.8, 1.5]]),
            Icon::Copy => {
                let at = |p: &[(f32, f32)]| self.path(&p.iter().map(|p| (x + p.0 * k, y + p.1 * k)).collect::<Vec<_>>(), c, 1.4 * k);
                at(&[(-1.2, -2.2), (5.2, -2.2), (6.2, -1.2), (6.2, 5.2), (5.2, 6.2), (-1.2, 6.2), (-2.2, 5.2), (-2.2, -1.2), (-1.2, -2.2)]);
                at(&[(-4.4, 2.2), (-5.2, 2.2), (-6.2, 1.2), (-6.2, -5.2), (-5.2, -6.2), (1.2, -6.2), (2.2, -5.2), (2.2, -4.4)]);
            }
            Icon::Check => lines(&[[-5.2, 0.4, -1.6, 4., 1.8], [-1.6, 4., 5.4, -4., 1.8]]),
            Icon::Cross => lines(&[[-4., -4., 4., 4., 1.5], [4., -4., -4., 4., 1.5]]),
            Icon::Restore => { // clockwise from the lower right, over the top, to an arrow that points on round the circle
                let at = |i: f32| { let (b, a) = (0.35 + i * 0.27).sin_cos(); (x + a * 5.2 * k, y + b * 5.2 * k) };
                self.path(&(0..=19).map(|i| at(i as f32)).collect::<Vec<_>>(), c, 1.5 * k);
                poly(&[(6.6, -6.8), (6.6, -1.4), (1.2, -1.4)]);
            }
            Icon::Gear => {
                for i in 0..8 { let (b, a) = (i as f32 * std::f32::consts::FRAC_PI_4).sin_cos(); lines(&[[a * 4.8, b * 4.8, a * 7., b * 7., 2.5]]) }
                self.ring(x, y, 4.2 * k, c, 2. * k);
            }
            Icon::Sound | Icon::Muted => {
                poly(&[(-7., -2.4), (-4., -2.4), (0., -6.), (0., 6.), (-4., 2.4), (-7., 2.4)]);
                if kind == Icon::Muted { lines(&[[2.6, -2.6, 7.4, 2.6, 1.5], [7.4, -2.6, 2.6, 2.6, 1.5]]) } else { lines(&[[2.6, -2.2, 3.4, 0., 1.5], [3.4, 0., 2.6, 2.2, 1.5], [5., -4.6, 6.6, 0., 1.5], [6.6, 0., 5., 4.6, 1.5]]) }
            }
        }
    }
}
pub fn target_properties(kind: D2D1_RENDER_TARGET_TYPE, alpha: D2D1_ALPHA_MODE, scale: f32) -> D2D1_RENDER_TARGET_PROPERTIES {
    D2D1_RENDER_TARGET_PROPERTIES { r#type: kind, pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: alpha }, dpiX: 96. * scale, dpiY: 96. * scale, ..Default::default() }
}
pub fn bitmap_properties(scale: f32) -> D2D1_BITMAP_PROPERTIES { D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE }, dpiX: 96. * scale, dpiY: 96. * scale } }
pub fn make_bitmap(rt: &ID2D1RenderTarget, i: &Image) -> Option<ID2D1Bitmap> {
    if i.px.is_empty() { return None }
    unsafe { rt.CreateBitmap(D2D_SIZE_U { width: i.w as u32, height: i.h as u32 }, Some(i.px.as_ptr() as _), i.w as u32 * 4, &bitmap_properties(1.)) }.ok()
}

// ---- screens -----------------------------------------------------------------
pub fn scale_of(m: HMONITOR) -> f32 { let (mut x, mut y) = (96, 96); unsafe { _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y) }; x as f32 / 96. }
/// The screen the game is on, else the main one, and its rectangle.
pub fn overlay_monitor() -> (HMONITOR, RECT) {
    let m = crate::games::target().monitor;
    let r = crate::games::monitor_info(m).rcMonitor;
    if r != RECT::default() { return (m, r) }
    let m = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    (m, crate::games::monitor_info(m).rcMonitor)
}
/// Whether the window in front is a game in Fullscreen, not in a window that fills the screen. Windows on top of it stay hidden
/// or make it minimise itself, even where it doesn't own the screen. Windows goes on reporting one that is in the background.
pub fn game_fullscreen() -> bool {
    let t = crate::games::target();
    t.game && t.hwnd == unsafe { GetForegroundWindow() } && unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}
/// Where notifications go: next to a game in Fullscreen, if there is another screen.
pub fn notice_monitor() -> (HMONITOR, RECT) {
    let (m, r) = overlay_monitor();
    if !game_fullscreen() { return (m, r) }
    let main = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let other = if main != m { Some(main) } else { crate::games::monitors().into_iter().find(|o| *o != m) };
    other.map_or((m, r), |o| (o, crate::games::monitor_info(o).rcMonitor))
}
/// A game in exclusive fullscreen has the screen to itself: no window can show over it.
pub fn screen_taken(m: HMONITOR) -> bool { unsafe {
    #[repr(C)]
    struct Open { name: [u16; 32], adapter: u32, luid: LUID, source: u32 } // as in d3dkmthk.h
    type Call = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;
    let Ok(g) = GetModuleHandleW(w!("gdi32.dll")) else { return false };
    let get = |n: PCSTR| GetProcAddress(g, n).map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, Call>(f));
    let (Some(open), Some(taken), Some(close)) = (get(s!("D3DKMTOpenAdapterFromGdiDisplayName")), get(s!("D3DKMTCheckVidPnExclusiveOwnership")), get(s!("D3DKMTCloseAdapter"))) else { return false };
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if !GetMonitorInfoW(m, &mut mi as *mut _ as _).as_bool() { return false }
    let mut o = Open { name: mi.szDevice, adapter: 0, luid: LUID::default(), source: 0 };
    if open(&mut o as *mut _ as _) < 0 { return false }
    let r = taken([o.adapter, o.source].as_mut_ptr() as _);
    close(&mut o.adapter as *mut _ as _);
    r == 0xC01E0006u32 as i32 // STATUS_GRAPHICS_PRESENT_OCCLUDED
} }

// ---- canvas ------------------------------------------------------------------
/// What a window shows, handed to the desktop compositor directly. A swap chain would do the same, but frame counters and game
/// recorders (RTSS, NVIDIA) take any program that presents one for a game.
pub struct Canvas { /** Draw here, then `show()` */ pub rt: ID2D1RenderTarget, ctx: ID3D11DeviceContext, tex: ID3D11Texture2D, dc: IDCompositionDevice, on: Option<OnScreen> }
struct OnScreen { surf: IDCompositionSurface, vis: IDCompositionVisual, target: IDCompositionTarget }
impl Canvas {
    pub fn new(dev: &ID3D11Device, h: HWND, w: i32, ht: i32, scale: f32) -> Result<Self> { unsafe {
        let tex = crate::gpu::made(|o| dev.CreateTexture2D(&crate::gpu::texture_desc(DXGI_FORMAT_B8G8R8A8_UNORM, w, ht, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE), None, o))?;
        let rt = d2d().CreateDxgiSurfaceRenderTarget(&tex.cast::<IDXGISurface>()?, &target_properties(D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ALPHA_MODE_IGNORE, scale))?;
        let dc: IDCompositionDevice = DCompositionCreateDevice(&dev.cast::<IDXGIDevice>()?)?;
        let on = OnScreen { target: dc.CreateTargetForHwnd(h, false)?, vis: dc.CreateVisual()?, surf: dc.CreateSurface(w as u32, ht as u32, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_IGNORE)? }; // false: under the text boxes
        on.vis.SetContent(&on.surf)?;
        on.target.SetRoot(&on.vis)?;
        Ok(Self { rt, ctx: dev.GetImmediateContext()?, tex, dc, on: Some(on) })
    } }
    /// `x`: how far to shift the picture.
    pub fn show(&self, x: f32) -> Result<()> { unsafe {
        let (on, mut at) = (self.on.as_ref().ok_or(E_POINTER)?, POINT::default());
        let t: ID3D11Texture2D = on.surf.BeginDraw(None, &mut at)?;
        self.ctx.CopySubresourceRegion(&t, 0, at.x as u32, at.y as u32, 0, &self.tex, 0, None);
        on.surf.EndDraw()?;
        on.vis.SetOffsetX2(x)?;
        self.dc.Commit()
    } }
}
impl Drop for Canvas { // while the window still exists
    // The compositor holds on to the surface, and with it the whole graphics device, until it is told to let go: release first, then commit.
    fn drop(&mut self) { unsafe {
        if let Some(on) = self.on.take() { _ = on.vis.SetContent(None); _ = on.target.SetRoot(None) }
        _ = self.dc.Commit(); _ = self.dc.WaitForCommitCompletion();
        self.ctx.ClearState(); self.ctx.Flush();
    } }
}

// ---- mouse -------------------------------------------------------------------
/// Where the mouse is and what it did since the last drawing. Everything is laid out, hit-tested and drawn in one pass.
#[derive(Default)]
pub struct Mouse { pub x: Cell<f32>, pub y: Cell<f32>, pub down: Cell<bool>, pub pressed: Cell<bool>, pub released: Cell<bool>, /** Over something to click */ pub hand: Cell<bool>, pub active: Cell<i32> }
impl Mouse {
    pub fn over(&self, r: &Rect) -> bool { r.has(self.x.get(), self.y.get()) }
    pub fn at(&self, l: LPARAM, scale: f32) { let p = mouse_at(l); self.x.set(p.0 as f32 / scale); self.y.set(p.1 as f32 / scale) }
    pub fn away(&self) { self.x.set(-1.); self.y.set(-1.) }
    pub fn click(&self, id: i32, hit: bool) -> bool {
        if hit { self.hand.set(true); if self.pressed.get() { self.active.set(id) } }
        hit && self.released.get() && self.active.get() == id
    }
    pub fn drawn(&self) { self.pressed.set(false); if self.released.replace(false) { self.active.set(0) } }
    pub fn reset(&self) { self.down.set(false); self.pressed.set(false); self.released.set(false); self.active.set(0); self.away() }
}
pub fn track_leave(h: HWND) { unsafe { _ = TrackMouseEvent(&mut TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 }) } }
/// Something to do once the drawing is finished.
pub type Job = Box<dyn FnOnce()>;

// ---- windows -----------------------------------------------------------------
pub const TOAST: PCWSTR = w!("simpleclips.toast");
pub const SIDEBAR: PCWSTR = w!("simpleclips.sidebar");
pub const MENU: PCWSTR = w!("simpleclips.menu");
pub const PREVIEW: PCWSTR = w!("simpleclips.preview");
pub const NAME: PCWSTR = w!("simpleclips.name");
/// Registers a window class; doing so again does nothing.
pub fn register(name: PCWSTR, f: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT) {
    let cursor = if name == NAME { unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default() } else { HCURSOR::default() };
    unsafe { RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(f), hInstance: hinstance(), lpszClassName: name, hCursor: cursor, ..Default::default() }) };
}
/// Mouse position in a message, in pixels.
pub fn mouse_at(l: LPARAM) -> (i32, i32) { (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32) }
pub fn low(v: usize) -> u32 { (v & 0xffff) as u32 }
pub fn high(v: usize) -> u32 { (v >> 16 & 0xffff) as u32 }
pub fn window_rect(h: HWND) -> RECT { let mut r = RECT::default(); unsafe { _ = GetWindowRect(h, &mut r) }; r }
pub fn window_text(h: HWND) -> String { let mut b = [0u16; 256]; unsafe { GetWindowTextW(h, &mut b) }; text(&b) }
pub fn window_pid(h: HWND) -> u32 { let mut p = 0; unsafe { GetWindowThreadProcessId(h, Some(&mut p)) }; p }
pub fn redraw(h: HWND) { if !h.is_invalid() { unsafe { _ = InvalidateRect(Some(h), None, false) } } }
pub fn set_cursor(hand: bool) { unsafe { SetCursor(LoadCursorW(None, if hand { IDC_HAND } else { IDC_ARROW }).ok()) }; }

fn overlays() -> Vec<HWND> {
    let mut v = Vec::new();
    for n in [TOAST, SIDEBAR, PREVIEW, NAME] {
        let mut h = None;
        while let Ok(k) = unsafe { FindWindowExW(None, h, n, None) } { if window_pid(k) == unsafe { GetCurrentProcessId() } { v.push(k) } h = Some(k) }
    }
    v
}
fn affinity(h: HWND, visible: bool) { unsafe { if SetWindowDisplayAffinity(h, if visible || app::visible_to_capture() { WDA_NONE } else { WDA_EXCLUDEFROMCAPTURE }).is_err() { log!("overlay: can't change capture visibility ({})", GetLastError().0) } } }
/// Or not, as the settings say.
pub fn hide_from_capture(h: HWND) { affinity(h, settings().overlay) }
/// Whatever the settings say.
pub fn never_capture(h: HWND) { affinity(h, false) }
/// All overlay windows, any thread.
pub fn set_overlay_capture(visible: bool) { for h in overlays() { affinity(h, visible) } }
pub fn overlay_on_screen() -> bool { overlays().into_iter().any(|h| unsafe { IsWindowVisible(h) }.as_bool()) }

/// The boxes for typing: dark, in the app's font.
pub const BOX: COLORREF = COLORREF(0x101010);
pub fn box_font(px: i32) -> HFONT { unsafe { CreateFontW(-px, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI")) } }
keep!(pub box_brush: HBRUSH = unsafe { CreateSolidBrush(BOX) });
pub fn color_box(dc: WPARAM) -> LRESULT { unsafe { let dc = HDC(dc.0 as _); SetTextColor(dc, COLORREF(0xf0f0f0)); SetBkColor(dc, BOX) }; LRESULT(box_brush().0 as isize) }
type BoxProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, usize, usize) -> LRESULT;
/// A real edit control, so selection, arrows, copy and paste just work.
pub fn make_box(parent: HWND, t: &str, x: i32, y: i32, w: i32, h: i32, font: HFONT, limit: usize, f: BoxProc) -> HWND { unsafe {
    let e = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), &crate::common::w(t), WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32), x, y, w, h, Some(parent), None, Some(hinstance()), None).unwrap_or_default();
    SendMessageW(e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    SendMessageW(e, windows::Win32::UI::Controls::EM_LIMITTEXT, Some(WPARAM(limit)), None);
    _ = windows::Win32::UI::Shell::SetWindowSubclass(e, Some(f), 1, 0);
    e
} }
pub fn select_all(e: HWND) { unsafe { SendMessageW(e, windows::Win32::UI::Controls::EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1))); } }
pub fn focus(h: HWND) { unsafe { _ = SetFocus(Some(h)) } }
