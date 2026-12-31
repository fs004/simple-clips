//! The tray icon's right-click menu, drawn like the overlay. Closes on a click elsewhere, Esc or a choice.
use crate::app::{self, Cmd};
use crate::common::*;
use crate::gfx::*;
use crate::log;
use crate::mp4::REC;
use crate::settings::settings;
use crate::sidebar::{self, hotkey_text};
use std::cell::{Cell, RefCell};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

enum Item { Line, Do(Cmd, &'static str, u32, bool), Switch(Cmd, &'static str, bool) }
impl Item {
    fn cmd(&self) -> Option<Cmd> { match self { Item::Line => None, Item::Do(c, _, _, on) => on.then_some(*c), Item::Switch(c, ..) => Some(*c) } }
    fn high(&self) -> f32 { if matches!(self, Item::Line) { 7. } else { ROW } }
}
#[derive(Default)]
struct State { h: Cell<HWND>, items: RefCell<Vec<Item>>, /** Under the mouse or picked with the arrow keys */ at: Cell<Option<usize>>, scale: Cell<f32> }
keep!(s: State = State::default());

const W: f32 = 204.;
const ROW: f32 = 25.;
const EDGE: f32 = 4.;
/// Where the text starts and ends
const IN: f32 = 12.;
/// Lifts the text onto the same line as the smaller shortcut beside it, which also centres it on the switches
const LIFT: f32 = 0.83;

fn draw(h: HWND, dc: HDC) -> Result<()> { unsafe {
    let mut r = RECT::default();
    GetClientRect(h, &mut r)?;
    // In software: a window with a swap chain is what frame counters take for a game.
    let rt = d2d().CreateDCRenderTarget(&target_properties(D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ALPHA_MODE_IGNORE, s().scale.get()))?;
    rt.BindDC(dc, &r)?;
    rt.BeginDraw();
    let p = Paint::new(&rt)?;
    p.clear(0x1a1a1a, 1.);
    let mut y = EDGE;
    for (i, item) in s().items.borrow().iter().enumerate() {
        let (row, hot) = (rc(EDGE, y, W - EDGE, y + item.high()), s().at.get() == Some(i) && item.cmd().is_some());
        if hot { p.round(row, 0x343434, 3.) }
        let label = |t: &str, on: bool| p.text(t, rc(IN, row.top - LIFT, 150., row.bottom - LIFT), if !on { 0x6a6a6a } else if hot { 0xffffff } else { 0xeeeeee }, 13., PLAIN);
        match item {
            Item::Line => p.rect(rc(IN, y + 3., W - IN, y + 4.), 0x343434),
            Item::Do(c, t, key, on) => {
                if matches!(c, Cmd::Sidebar) { p.text(t, rc(IN, row.top - LIFT, 150., row.bottom - LIFT), if hot { accent_hot() } else { accent() }, 13., BOLD) } else { label(t, *on) }
                if *key != 0 { p.text(&hotkey_text(*key), rc(100., row.top, W - IN, row.bottom), if *on { 0x979797 } else { 0x5a5a5a }, 11., RIGHT) }
            }
            Item::Switch(_, t, on) => {
                label(t, true);
                let (x, m) = (W - IN - 24., (row.top + row.bottom) / 2.);
                p.round(rc(x, m - 5., x + 24., m + 5.), if *on { accent_dim() } else { 0x4a4a4a }, 5.);
                p.dot(if *on { x + 18. } else { x + 6. }, m, 6.5, if *on { accent() } else { 0xa8a8a8 }, 1.);
            }
        }
        y += item.high();
    }
    rt.EndDraw(None, None)
} }
fn row_at(l: LPARAM) -> Option<usize> {
    let ((x, y), k) = (mouse_at(l), s().scale.get());
    let (x, y, mut top) = (x as f32 / k, y as f32 / k, EDGE);
    s().items.borrow().iter().position(|i| { let r = rc(EDGE, top, W - EDGE, top + i.high()); top = r.bottom; r.has(x, y) })
}
fn point(i: Option<usize>) { if s().at.replace(i) != i { redraw(s().h.get()) } }
/// The next row that can be chosen, round the ends.
fn step(by: isize) {
    let items = s().items.borrow();
    let n = items.len() as isize;
    let from = s().at.get().map_or(if by > 0 { -1 } else { n }, |i| i as isize);
    let to = (1..=n).map(|k| (from + by * k).rem_euclid(n) as usize).find(|i| items[*i].cmd().is_some());
    drop(items);
    point(to);
}
fn close() { let h = s().h.take(); if !h.is_invalid() { unsafe { _ = DestroyWindow(h) } } }
fn choose(i: Option<usize>) {
    let Some(c) = i.and_then(|i| s().items.borrow().get(i).and_then(Item::cmd)) else { return };
    if matches!(c, Cmd::Sidebar) && !app::testing() { unsafe { _ = SetForegroundWindow(main_window()) } } // stay in front, or Windows may not let the overlay have the keyboard
    close();
    post(main_window(), WM_APP_CMD, c as usize, 0);
}
unsafe extern "system" fn proc(h: HWND, u: u32, a: WPARAM, l: LPARAM) -> LRESULT { unsafe {
    match u {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(h, &mut ps);
            if let Err(e) = draw(h, dc) { log!("menu: can't draw {}", Hr(&e)) }
            _ = EndPaint(h, &ps);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_SETCURSOR => { set_cursor(false); return LRESULT(1) }
        WM_MOUSEMOVE => { track_leave(h); point(row_at(l)) }
        WM_MOUSELEAVE => point(None),
        WM_LBUTTONUP | WM_RBUTTONUP => choose(row_at(l)),
        WM_KEYDOWN => match VIRTUAL_KEY(a.0 as u16) { VK_DOWN => step(1), VK_UP => step(-1), VK_RETURN | VK_SPACE => choose(s().at.get()), VK_ESCAPE => close(), _ => {} },
        WM_ACTIVATE if low(a.0) == WA_INACTIVE && !app::testing() => close(),
        WM_CLOSE => close(),
        _ => return DefWindowProcW(h, u, a, l),
    }
    LRESULT(0)
} }
/// Opens it beside `x`, `y`, on whichever side there is room.
pub fn open(x: i32, y: i32) { unsafe {
    close();
    let set = settings();
    *s().items.borrow_mut() = vec![
        Item::Do(Cmd::Save, "Save clip", set.hk_save, set.replay_on),
        Item::Do(Cmd::Record, if REC.active() { "Stop recording" } else { "Record" }, set.hk_record, true),
        Item::Do(Cmd::Shot, "Screenshot", set.hk_shot, true),
        Item::Line,
        Item::Switch(Cmd::Toggle, "Instant Replay", set.replay_on),
        Item::Switch(Cmd::Mic, "Microphone", set.mic_on),
        Item::Line,
        Item::Do(Cmd::Sidebar, if sidebar::is_open() { "Close overlay" } else { "Open overlay" }, set.hk_sidebar, true),
        Item::Switch(Cmd::Autostart, "Start with Windows", app::autostart()),
        Item::Do(Cmd::Quit, "Quit", 0, true),
    ];
    let m = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    _ = GetMonitorInfoW(m, &mut mi);
    let (k, r) = (scale_of(m), mi.rcMonitor);
    let high = EDGE * 2. + s().items.borrow().iter().map(Item::high).sum::<f32>();
    let (cw, ch) = ((W * k) as i32, (high * k) as i32);
    let left = if x + cw > r.right { x - cw } else { x }.clamp(r.left, r.right - cw);
    let top = if y + ch > r.bottom { y - ch } else { y }.clamp(r.top, r.bottom - ch);
    s().scale.set(k); s().at.set(None);
    register(MENU, proc);
    let Ok(h) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, MENU, w!("simple clips"), WS_POPUP, left, top, cw, ch, None, None, Some(hinstance()), None) else { return };
    s().h.set(h);
    let (round, line) = (DWMWCP_ROUNDSMALL, 0x3a3a3au32);
    _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
    _ = DwmSetWindowAttribute(h, DWMWA_BORDER_COLOR, &line as *const _ as _, 4);
    never_capture(h); // or choosing Screenshot could catch the menu on its way out
    if app::testing() { _ = ShowWindow(h, SW_SHOWNOACTIVATE); } else { _ = ShowWindow(h, SW_SHOW); _ = SetForegroundWindow(h); }
} }
