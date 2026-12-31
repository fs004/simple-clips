//! The overlay on the left (called sidebar in the code): recent clips, Instant Replay, settings.
//!
//! Everything is laid out, hit-tested and drawn in one pass. The window, its GPU resources and thumbnails exist only while the
//! overlay is open.
use crate::app::{self, Cmd, send};
use crate::audio::{AUDIO, Device, list_devices};
use crate::common::*;
use crate::games::*;
use crate::gfx::*;
use crate::log;
use crate::mp4::REC;
use crate::preview;
use crate::settings::*;
use crate::update;
use crate::toast::{Sign, Toast};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::EnhancedStorage::PKEY_Media_Duration;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Time::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::Common::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const WIDTH: f32 = 480.;
const PAD: f32 = 24.;
const EDGE: f32 = WIDTH - PAD;
const COL: f32 = (WIDTH - PAD * 2. - 20.) / 3.;
const CARD_H: f32 = 122.;
const NO_FOLDER: &str = "No folder";

const K_CLIP: usize = 1;
const K_RECORDING: usize = 2;
const K_SHOT: usize = 3;
struct Recent { path: String, title: String, game: String, day: String, time: String, kind: usize, t: u64 }
impl Recent { fn key(&self) -> String { format!("{}|{}", self.path, self.t) } }
pub struct Recents { turn: i32, list: Vec<Recent>, bytes: u64 }
// Thumbnails load on demand for whatever is on screen, and old ones are dropped again.
struct Pic { img: Image, bmp: Option<ID2D1Bitmap>, sec: i32, used: u64 }
#[derive(Default)]
struct Queue { q: VecDeque<(String, String)>, busy: HashSet<String>, stop: bool }
struct Loader { m: Mutex<Queue>, cv: Condvar, size: i32 }
pub struct Picture { from: Arc<Loader>, key: String, img: Image, sec: i32 }

// Views: the overlay itself, the gallery, the gallery's list of games, and the skipped games. Each keeps its scroll position.
#[derive(Clone, Copy, PartialEq, Default)]
enum View { #[default] Main, Gallery, Games, Skip }
struct Row { y: f32, first: usize, n: usize }
#[derive(Clone, Copy, PartialEq, Default)]
enum Drag { #[default] No, Bar, Slider(i32), /** The colour picker's square */ Shade, Hue }

#[derive(Default)]
struct State {
    h: Cell<HWND>, canvas: RefCell<Option<Canvas>>, m: Mouse, after: RefCell<Option<Job>>,
    scale: Cell<f32>, height: Cell<f32>, y: Cell<f32>, scroll: Cell<f32>, content: Cell<f32>, /** From where to where the update setting covers the page */ cover: Cell<(f32, f32)>, anim: Cell<f32>, t0: Cell<i64>, closing: Cell<bool>, /** A dialog of ours is up */ modal: Cell<bool>, mon: Cell<RECT>,
    prev: Cell<HWND>, /** A game had the screen to itself */ owned: Cell<bool>, /** It was minimised for the overlay */ full: Cell<bool>, tries: Cell<i32>, settle: Cell<i64>, next_try: Cell<i64>,
    /// The open section and device list
    open: Cell<&'static str>, drop: Cell<&'static str>, sec_h: RefCell<HashMap<&'static str, f32>>, sec_top: Cell<f32>,
    edit: Cell<i32>, edit_text: RefCell<String>, edit_done: Cell<bool>, drag: Cell<Drag>, drag_val: Cell<i32>, grab: Cell<f32>, /** What the colour picker points at: a grey has no hue of its own */ hsv: Cell<(f32, f32, f32)>,
    hk_row: Cell<i32>, hk_done: Cell<Option<(i32, u32)>>, picked: RefCell<Option<(i32, String)>>,
    /// The file being asked about, the one being renamed
    confirm: RefCell<String>, rename: RefCell<String>, asked_at: Cell<i64>, name_box: Cell<HWND>, font: Cell<HFONT>,
    recents: RefCell<Vec<Rc<Recent>>>, bytes: Cell<u64>, loaded: Cell<bool>, pics: RefCell<HashMap<String, Pic>>, loader: RefCell<Option<Arc<Loader>>>, want: RefCell<Vec<(String, String)>>, frame: Cell<u64>,
    view: Cell<View>, saved: [Cell<f32>; 4], /** Where the scrolling part starts */ top: Cell<f32>, /** Nothing above this reacts */ clip: Cell<f32>,
    game: RefCell<String>, kind: Cell<usize>, rows: RefCell<Vec<Row>>, show: RefCell<Vec<usize>>, games: RefCell<Vec<(String, usize)>>, counts: Cell<[usize; 4]>, gallery_h: Cell<f32>,
    find_box: Cell<HWND>, query: RefCell<String>, found: RefCell<Vec<usize>>, /** Name, running now */ skip: RefCell<Vec<(String, bool)>>,
    mics: RefCell<Vec<Device>>, speakers: RefCell<Vec<Device>>, autostart: Cell<(i64, bool)>, shown_sec: Cell<i64>,
}
keep!(s: State = { let s = State::default(); s.m.away(); s.scale.set(1.); s });
/// Which scan of the gallery is the latest.
static TURN: AtomicI32 = AtomicI32::new(0);

pub fn refresh() { redraw(s().h.get()) }
fn after(f: impl FnOnce() + 'static) { *s().after.borrow_mut() = Some(Box::new(f)) }
fn commit(n: &Settings) { let n = n.clone(); after(move || app::apply(n)) }
/// From the tray menu: look it up again.
pub fn autostart_changed() { s().autostart.set((0, false)); refresh() }
pub fn is_open() -> bool { !s().h.get().is_invalid() && !s().closing.get() }
fn clock(n: i32) -> String { format!("{:02}:{:02}", n / 60, n % 60) }
fn fail(t: &str) { Toast::new(Sign::Warn, t).post() }

pub fn hotkey_text(k: u32) -> String {
    if k == 0 { return "Not set".into() }
    let (m, vk) = (HOT_KEY_MODIFIERS(k >> 16), k & 0xffff);
    let mut r: String = [(MOD_CONTROL, "Ctrl+"), (MOD_ALT, "Alt+"), (MOD_SHIFT, "Shift+"), (MOD_WIN, "Win+")].iter().filter(|x| m.contains(x.0)).map(|x| x.1).collect();
    let sc = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX) };
    let extended = sc & 0xe000 != 0 || (VK_PRIOR.0 as u32..=VK_DELETE.0 as u32).contains(&vk);
    let mut b = [0u16; 40];
    if unsafe { GetKeyNameTextW(((sc & 0xff) << 16 | (extended as u32) << 24) as i32, &mut b) } != 0 { r += &text(&b) } else { r += &format!("Key {vk}") }
    r
}
fn end_hotkey(v: Option<u32>) { let s = s(); let row = s.hk_row.take(); if row == 0 { return } if let Some(v) = v { s.hk_done.set(Some((row, v))) } app::hotkeys(true); refresh() }

// ---- files -------------------------------------------------------------------
fn open_path(p: &str, reveal: bool) { unsafe {
    if !reveal { ShellExecuteW(None, w!("open"), &w(p), None, None, SW_SHOWNORMAL); return }
    let id = ILCreateFromPathW(&w(p));
    if !id.is_null() { _ = SHOpenFolderAndSelectItems(id, None, 0); ILFree(Some(id)) }
} }
/// Windows' own dialog for choosing a folder, starting at `folder`, or a program.
fn pick(folder: Option<&str>) -> Option<String> { unsafe {
    let s = s();
    s.modal.set(true);
    let r = (|| {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)?;
        if let Some(f) = folder { d.SetOptions(d.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?; if let Ok(i) = SHCreateItemFromParsingName::<_, _, IShellItem>(&w(f), None) { _ = d.SetFolder(&i) } }
        else { _ = d.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("Programs"), pszSpec: w!("*.exe") }]); _ = d.SetTitle(w!("Choose the game's program")) }
        d.Show(Some(s.h.get()))?;
        Ok::<_, Error>(take_text(d.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?))
    })();
    s.modal.set(false);
    r.ok().filter(|r| !r.is_empty())
} }
pub fn show_media(path: &str, in_folder: bool) { preview::close(""); open_path(path, in_folder) }
pub fn take_focus() { let s = s(); if !s.name_box.get().is_invalid() || !s.find_box.get().is_invalid() { focus(s.h.get()) } }
fn is_image(n: &str) -> bool { let e = split_ext(n).1; e.eq_ignore_ascii_case(".png") || e.eq_ignore_ascii_case(".jpg") }
fn view(path: &str) { let s = s(); if !preview::open(s.h.get(), s.mon.get(), s.scale.get(), WIDTH, path, file_of(dir_of(path)), is_image(path)) { open_path(path, false) } }

/// The viewer's arrows go through what is listed: everything, or what the gallery is filtered to. The list has the newest first.
fn beside(path: &str, step: isize) -> Option<String> {
    let (all, show) = (s().recents.borrow(), s().show.borrow());
    let find = |n: usize, at: &dyn Fn(usize) -> usize| (0..n).find(|i| all[at(*i)].path == path).map(|i| i.checked_add_signed(step).filter(|k| *k < n).map(|k| all[at(k)].path.clone()));
    let listed = if matches!(s().view.get(), View::Gallery | View::Games) { find(show.len(), &|i| show[i]) } else { None };
    listed.or_else(|| find(all.len(), &|i| i)).flatten()
}
pub fn has_beside(path: &str, step: isize) -> bool { beside(path, step).is_some() }
/// Keeps it in sight in the gallery.
fn reveal(path: &str) {
    let s = s();
    if s.view.get() != View::Gallery { return }
    let (all, show) = (s.recents.borrow(), s.show.borrow());
    if let Some(r) = s.rows.borrow().iter().find(|r| (r.first..r.first + r.n).any(|k| all[show[k]].path == path)) {
        let room = s.height.get() - s.top.get();
        if r.y < s.scroll.get() { s.scroll.set((r.y - 30.).max(0.)) } else if r.y + CARD_H > s.scroll.get() + room { s.scroll.set(r.y + CARD_H - room) }
        refresh();
    }
}
/// Shows the one before (-1) or after (1) in the viewer.
pub fn step_media(step: isize) { if let Some(n) = beside(&preview::path(), step) { view(&n); reveal(&n) } }

/// Windows destroys what the Recycle Bin can't hold (network folders, files too big for it) without a word. This calls it off.
#[implement(IFileOperationProgressSink)]
struct OnlyRecycle { refused: Arc<AtomicBool> }
type Item<'a> = Ref<'a, IShellItem>;
#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for OnlyRecycle_Impl {
    fn PreDeleteItem(&self, f: u32, _: Item) -> Result<()> { if f & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 != 0 { return Ok(()) } self.refused.store(true, Relaxed); Err(E_ABORT.into()) }
    fn StartOperations(&self) -> Result<()> { Ok(()) }
    fn FinishOperations(&self, _: HRESULT) -> Result<()> { Ok(()) }
    fn PreRenameItem(&self, _: u32, _: Item, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostRenameItem(&self, _: u32, _: Item, _: &PCWSTR, _: HRESULT, _: Item) -> Result<()> { Ok(()) }
    fn PreMoveItem(&self, _: u32, _: Item, _: Item, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostMoveItem(&self, _: u32, _: Item, _: Item, _: &PCWSTR, _: HRESULT, _: Item) -> Result<()> { Ok(()) }
    fn PreCopyItem(&self, _: u32, _: Item, _: Item, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostCopyItem(&self, _: u32, _: Item, _: Item, _: &PCWSTR, _: HRESULT, _: Item) -> Result<()> { Ok(()) }
    fn PostDeleteItem(&self, _: u32, _: Item, _: HRESULT, _: Item) -> Result<()> { Ok(()) }
    fn PreNewItem(&self, _: u32, _: Item, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostNewItem(&self, _: u32, _: Item, _: &PCWSTR, _: &PCWSTR, _: u32, _: HRESULT, _: Item) -> Result<()> { Ok(()) }
    fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> { Ok(()) }
    fn ResetTimer(&self) -> Result<()> { Ok(()) }
    fn PauseTimer(&self) -> Result<()> { Ok(()) }
    fn ResumeTimer(&self) -> Result<()> { Ok(()) }
}
fn recycle(path: &str) -> bool { unsafe {
    // Windows' progress window has to stay away: it takes the focus and hands it to whatever is behind the overlay.
    let (s, refused) = (s(), Arc::new(AtomicBool::new(false)));
    s.modal.set(true);
    let mut aborted = false;
    let r = (|| {
        let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        let it: IShellItem = SHCreateItemFromParsingName(&w(path), None)?;
        _ = op.SetOwnerWindow(s.h.get());
        op.SetOperationFlags(FOF_ALLOWUNDO | FOF_SILENT | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_NOERRORUI | FOFX_RECYCLEONDELETE | FOFX_ADDUNDORECORD)?;
        let only: IFileOperationProgressSink = OnlyRecycle { refused: refused.clone() }.into();
        let r = op.DeleteItem(&it, &only).and_then(|_| op.PerformOperations());
        aborted = op.GetAnyOperationsAborted().is_ok_and(|a| a.as_bool());
        r
    })();
    let mut m = MSG::default();
    _ = PeekMessageW(&mut m, None, 0, 0, PM_NOREMOVE); // lets a change of focus arrive while it still doesn't count
    if is_open() && !app::testing() && window_pid(GetForegroundWindow()) != GetCurrentProcessId() { _ = SetForegroundWindow(s.h.get()); _ = PeekMessageW(&mut m, None, 0, 0, PM_NOREMOVE); }
    s.modal.set(false);
    if attributes(path).is_none() { log!("recycled {path}"); return true }
    log!("recycle {} aborted={aborted}", r.err().map_or("ok".into(), |e| Hr(&e).to_string()));
    fail(if refused.load(Relaxed) { "The Recycle Bin can't hold this one. You can still delete it permanently." } else { "Couldn't move it to the Recycle Bin. Is it open somewhere?" });
    false
} }
/// Tries again for a moment while something else still has the file open.
fn patiently(f: impl Fn() -> Result<()>) -> Result<()> { let mut r = f(); for _ in 0..10 { if !r.as_ref().is_err_and(|e| is_code(e, ERROR_SHARING_VIOLATION)) { break } sleep(30); r = f() } r }
fn delete(path: &str) -> bool { let ok = patiently(|| delete_file(path)).is_ok(); if ok { log!("deleted {path}") } else { fail("Couldn't delete it. Is it open somewhere?") } ok }
/// To the Recycle Bin or for good. The viewer goes on to the one made before it, else the one made after it, else it closes.
pub fn remove(path: &str, to_bin: bool) {
    let s = s();
    let shown = preview::path() == path;
    let next = if shown { beside(path, 1).or_else(|| beside(path, -1)) } else { None };
    if shown { preview::release(path) }
    let gone = if to_bin { recycle(path) } else { delete(path) };
    if !is_open() { return }
    if gone { s.recents.borrow_mut().retain(|c| c.path != path); arrange() } // at once; the rescan confirms it
    if shown { match next { _ if !gone => view(path), None => { preview::close(""); } Some(n) => { preview::move_on(); view(&n); reveal(&n) } } }
    recents_changed();
}

// Clips are told apart by the .DVR in their names. One renamed without it carries a small tag instead, in a second stream of the
// file (NTFS), which stays with it through later renames and moves.
fn auto_clip(n: &str) -> bool { n.contains(".DVR") }
fn tag_of(path: &str) -> HSTRING { w(&format!("{path}:simpleclips.clip")) }
fn tagged_clip(path: &str) -> bool { unsafe { GetFileAttributesW(&tag_of(path)) != INVALID_FILE_ATTRIBUTES } }
fn tag_clip(path: &str) { unsafe {
    let mut d = WIN32_FILE_ATTRIBUTE_DATA::default();
    let known = GetFileAttributesExW(&w(path), GetFileExInfoStandard, &mut d as *mut _ as _).is_ok();
    match CreateFileW(&tag_of(path), GENERIC_WRITE.0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, None, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, None) {
        Ok(h) => { let f = File(h); f.write(b"1"); if known { _ = SetFileTime(f.0, None, None, Some(&d.ftLastWriteTime)) } } // its date stays the day it was recorded
        Err(e) => log!("can't tag the clip {}", Hr(&e)),
    }
} }
pub fn rename_media(from: &str, name: &str) {
    let (file, dir) = (file_of(from), dir_of(from));
    let (ext, stem) = (split_ext(file).1, clean_name(name));
    if stem.is_empty() || format!("{stem}{ext}") == file { return }
    let (to, shown) = (format!("{dir}\\{stem}{ext}"), preview::path() == from);
    if shown { preview::release(from) }
    let r = patiently(|| move_file(from, &to));
    match &r {
        Ok(()) => { // show it at once, thumbnail included; the rescan confirms it
            log!("renamed to {stem}{ext}");
            if auto_clip(file) && !auto_clip(&stem) && !is_image(file) { tag_clip(&to) }
            for c in s().recents.borrow_mut().iter_mut().filter(|c| c.path == from) {
                let n = Rc::new(Recent { path: to.clone(), title: stem.clone(), game: c.game.clone(), day: c.day.clone(), time: c.time.clone(), ..**c });
                let mut pics = s().pics.borrow_mut();
                if let Some(p) = pics.remove(&c.key()) { pics.insert(n.key(), p); }
                *c = n;
            }
        }
        Err(e) => fail(if is_code(e, ERROR_ALREADY_EXISTS) || is_code(e, ERROR_FILE_EXISTS) { "There is already a file with that name" } else { "Couldn't rename it. Is it open somewhere?" }),
    }
    if shown { view(if r.is_ok() { &to } else { from }) }
    recents_changed();
}

// ---- boxes for typing --------------------------------------------------------
fn font() -> HFONT { let s = s(); if s.font.get().is_invalid() { s.font.set(box_font((13.5 * s.scale.get()) as i32)) } s.font.get() }
fn px(v: f32) -> i32 { (v * s().scale.get()) as i32 }
fn end_rename(save: bool) {
    let b = s().name_box.take();
    if b.is_invalid() { return }
    let (from, t) = (s().rename.take(), window_text(b));
    unsafe { _ = DestroyWindow(b) }
    refresh();
    if save { rename_media(&from, &t) }
}
fn end_or_enter(u: u32, a: WPARAM) -> Option<VIRTUAL_KEY> { let k = VIRTUAL_KEY(a.0 as u16); ((u == WM_CHAR || u == WM_KEYDOWN) && (k == VK_RETURN || k == VK_ESCAPE)).then_some(k) }
fn parent(h: HWND) -> HWND { unsafe { GetParent(h) }.unwrap_or_default() }
unsafe extern "system" fn name_proc(h: HWND, u: u32, a: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT { unsafe {
    if u == WM_GETDLGCODE { return LRESULT(DLGC_WANTALLKEYS as isize | DefSubclassProc(h, u, a, l).0) }
    if let Some(k) = end_or_enter(u, a) { if u == WM_KEYDOWN { let p = parent(h); end_rename(k == VK_RETURN); if !p.is_invalid() { focus(p) } } return LRESULT(0) }
    let r = DefSubclassProc(h, u, a, l);
    if u == WM_KILLFOCUS && s().name_box.get() == h { post(parent(h), WM_APP_REFRESH, 0, h.0 as isize); }
    r
} }
fn begin_rename(path: &str, at: Rect) {
    let s = s();
    *s.rename.borrow_mut() = path.into();
    s.confirm.borrow_mut().clear();
    let e = make_box(s.h.get(), split_ext(file_of(path)).0, px(at.left), px(at.top), px(at.right - at.left), px(at.bottom - at.top), font(), 180, name_proc);
    s.name_box.set(e);
    focus(e); select_all(e);
}
fn end_find() {
    let b = s().find_box.take();
    if b.is_invalid() { return }
    let had = unsafe { GetFocus() } == b;
    unsafe { _ = DestroyWindow(b) }
    s().query.borrow_mut().clear();
    if had && !s().h.get().is_invalid() { focus(s().h.get()) }
}
fn begin_find() {
    let e = make_box(s().h.get(), "", px(PAD + 34.), px(155.), px(WIDTH - PAD * 2. - 44.), px(20.), font(), 60, find_proc);
    s().find_box.set(e);
    focus(e);
    find();
}
fn clear_find() { let b = s().find_box.get(); if !b.is_invalid() { unsafe { _ = SetWindowTextW(b, w!("")) } } }
unsafe extern "system" fn find_proc(h: HWND, u: u32, a: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT { unsafe {
    let s = s();
    if let Some(k) = end_or_enter(u, a) {
        if u == WM_CHAR { return LRESULT(0) }
        let (typed, skip) = (!s.query.borrow().is_empty(), s.view.get() == View::Skip);
        if k == VK_ESCAPE { if typed { clear_find() } else { go(if skip { View::Main } else { View::Gallery }) } return LRESULT(0) }
        let first = s.found.borrow().first().copied();
        if let (true, Some(i)) = (typed, first) {
            if skip { let n = s.skip.borrow()[i].0.clone(); flip_skip(&n) } else { let n = s.games.borrow()[i].0.clone(); pick_game(&n) }
        }
        return LRESULT(0);
    }
    if u == WM_KEYDOWN && (a.0 == VK_PRIOR.0 as usize || a.0 == VK_NEXT.0 as usize) { SendMessageW(parent(h), u, Some(a), Some(l)); return LRESULT(0) }
    let r = DefSubclassProc(h, u, a, l);
    if u == WM_PAINT && GetWindowTextLengthW(h) == 0 {
        let dc = GetDC(Some(h));
        let o = SelectObject(dc, font().into());
        SetBkMode(dc, TRANSPARENT); SetTextColor(dc, COLORREF(0x808080));
        let mut q = RECT::default();
        _ = GetClientRect(h, &mut q);
        q.left += 2;
        DrawTextW(dc, &mut wide("Search games"), &mut q, DT_SINGLELINE | DT_LEFT | DT_TOP);
        SelectObject(dc, o);
        ReleaseDC(Some(h), dc);
    }
    r
} }

// ---- lists -------------------------------------------------------------------
fn go(v: View) {
    let s = s();
    s.saved[s.view.get() as usize].set(s.scroll.get());
    s.cover.set((0., 0.));
    s.view.set(v); s.scroll.set(s.saved[v as usize].get()); s.confirm.borrow_mut().clear();
    end_find();
    if v == View::Skip { build_skip() }
    if v == View::Games || v == View::Skip { s.scroll.set(0.); begin_find() }
    refresh();
}
fn back() -> View { if s().view.get() == View::Games { View::Gallery } else { View::Main } }
fn by_name(a: &str, b: &str) -> std::cmp::Ordering { unsafe { CompareStringOrdinal(&wide(a), &wide(b), true) }.0.cmp(&CSTR_EQUAL.0) }
/// Sorts the files into day headings and rows of three, for the chosen game and type.
fn arrange() {
    let s = s();
    let (mut show, mut rows, mut counts, mut g, mut all) = (vec![], vec![], [0; 4], BTreeMap::<String, usize>::new(), 0);
    {
        let (list, kind, game) = (s.recents.borrow(), s.kind.get(), s.game.borrow());
        for (i, c) in list.iter().enumerate() {
            let (k, a) = (kind == 0 || c.kind == kind, game.is_empty() || c.game == *game);
            if k { *g.entry(c.game.clone()).or_default() += 1; all += 1 }
            if a { counts[0] += 1; counts[c.kind] += 1 }
            if k && a { show.push(i) }
        }
        if !game.is_empty() { g.entry(game.clone()).or_default(); }
        let (mut y, mut i) = (14., 0);
        while i < show.len() {
            let day = &list[show[i]].day;
            rows.push(Row { y, first: i, n: 0 });
            y += 28.;
            let end = i + show[i..].iter().take_while(|k| list[**k].day == *day).count();
            while i < end { let n = (end - i).min(3); rows.push(Row { y, first: i, n }); y += CARD_H; i += n }
            y += 8.;
        }
        s.gallery_h.set(y + 10.);
    }
    let mut games: Vec<_> = g.into_iter().collect();
    games.sort_by(|a, b| by_name(&a.0, &b.0));
    games.insert(0, (String::new(), all));
    *s.show.borrow_mut() = show; *s.rows.borrow_mut() = rows; *s.games.borrow_mut() = games; s.counts.set(counts);
    if s.view.get() == View::Skip { build_skip() }
    find();
}
fn pick_game(name: &str) { let s = s(); *s.game.borrow_mut() = name.into(); s.saved[View::Gallery as usize].set(0.); arrange(); go(View::Gallery) }
/// The games matching what is typed; "All games" only shows while nothing is.
fn find() {
    let s = s();
    let q = wide(&s.query.borrow());
    let fits = |n: &str| q.is_empty() || (!n.is_empty() && unsafe { FindStringOrdinal(FIND_FROMSTART, &wide(n), &q, true) } >= 0);
    let r = if s.view.get() == View::Skip { s.skip.borrow().iter().enumerate().filter(|g| fits(&g.1.0)).map(|g| g.0).collect() } else { s.games.borrow().iter().enumerate().filter(|g| fits(&g.1.0)).map(|g| g.0).collect() };
    *s.found.borrow_mut() = r;
}
/// Games to choose from: the one that is running, the ones already skipped, then every game with a folder in the gallery.
fn build_skip() {
    let s = s();
    let (mut out, mut seen) = (vec![], HashSet::new());
    let mut add = |n: &str, playing| { let k = n.to_lowercase(); if !n.is_empty() && k != "desktop" && n != NO_FOLDER && seen.insert(k) { out.push((n.to_string(), playing)) } };
    let t = target();
    if t.game { add(&t.name, true) }
    let gallery: BTreeSet<String> = s.recents.borrow().iter().map(|c| c.game.clone()).collect();
    for mut v in [skipped_games(&settings()), gallery.into_iter().collect()] { v.sort_by(|a, b| by_name(a, b)); for n in v { add(&n, false) } }
    *s.skip.borrow_mut() = out;
}
fn flip_skip(name: &str) { let mut n = (*settings()).clone(); let on = !is_skipped(&n, name); set_skipped(&mut n, name, on); app::apply(n); refresh() }
fn add_skip() {
    let Some(p) = pick(None) else { return };
    let mut n = (*settings()).clone();
    set_skipped(&mut n, &folder_name(&p, HWND::default()).0, true);
    app::apply(n);
    build_skip(); clear_find(); find(); refresh();
}

// ---- parts of the page -------------------------------------------------------
const COLOR_CODE: i32 = 171;
const WHEN: &str = "When simple clips starts and when you open this overlay";
/// One drawing. `y` moves down the page as parts are added.
struct Ui { p: Paint, s: &'static State }
impl Ui {
    fn y(&self) -> f32 { self.s.y.get() }
    fn gap(&self, h: f32) { self.s.y.set(self.y() + h) }
    fn hit(&self, r: Rect) -> bool { let (y, c) = (self.s.m.y.get(), self.s.cover.get()); y >= self.s.clip.get() && !(y >= c.0 && y < c.1) && self.s.m.over(&r) }
    fn idle(&self) -> bool { self.s.drag.get() == Drag::No }
    fn click(&self, id: i32, r: Rect) -> bool { self.s.m.click(id, self.hit(r) && self.idle()) }
    fn line(&self) { self.p.rect(rc(PAD, self.y(), EDGE, self.y() + 1.), 0x343434) }
    fn chevron(&self, cx: f32, cy: f32, w: f32, h: f32, up: bool, c: u32) { let d = if up { -h } else { h }; self.p.path(&[(cx - w, cy - d), (cx, cy + d), (cx + w, cy - d)], c, 1.8) }
    fn switch(&self, x: f32, y: f32, on: bool) { self.p.round(rc(x, y - 7., x + 34., y + 7.), if on { accent_dim() } else { 0x4a4a4a }, 7.); self.p.dot(if on { x + 29. } else { x + 5. }, y, 10., if on { accent() } else { 0xa8a8a8 }, 1.) }

    fn toggle(&self, id: i32, title: &str, desc: &str, on: bool) -> bool {
        let (y, w) = (self.y(), EDGE - PAD - 64.);
        let dh = if desc.is_empty() { 0. } else { text_height(desc, 13., w) + 3. };
        let h = 24. + dh;
        self.p.text(title, rc(PAD, y, PAD + w, y + 24.), 0xeeeeee, 15.5, PLAIN);
        if dh > 0. { self.p.text(desc, rc(PAD, y + 26., PAD + w, y + 26. + dh), 0x979797, 13., WRAP) }
        let hit = self.click(id, rc(PAD, y - 4., EDGE, y + h + 4.));
        self.switch(EDGE - 40., y + 12., on);
        self.gap(h + 18.);
        hit
    }
    fn choice(&self, id: i32, title: &str, o: &[&str], cur: i32) -> i32 {
        let (y, n, l, mut r) = (self.y(), o.len() as i32, 210., cur);
        self.p.text(title, rc(PAD, y, 200., y + 28.), 0xeeeeee, 15.5, PLAIN);
        let (a, b) = (rc(l, y, l + 32., y + 28.), rc(EDGE - 32., y, EDGE, y + 28.));
        if self.click(id, a) { r = (cur + n - 1) % n }
        if self.click(id + 1, rc(l + 32., y, EDGE, y + 28.)) { r = (cur + 1) % n }
        let chev = |x: f32, d: f32, hot| self.p.path(&[(x + 3. * d, y + 8.), (x - 3. * d, y + 14.), (x + 3. * d, y + 20.)], if hot { 0xffffff } else { 0xb0b0b0 }, 1.8);
        chev(l + 16., 1., self.hit(a)); chev(EDGE - 16., -1., self.hit(b));
        self.p.text(o.get(cur as usize).unwrap_or(&"Custom"), rc(l + 32., y, EDGE - 32., y + 28.), 0xe2e2e2, 14.5, CENTER);
        self.gap(44.);
        r
    }
    /// True once, when the user lets go of the handle or confirms a typed value. `unit` "clock" shows minutes and seconds.
    fn slider(&self, id: i32, title: &str, desc: &str, v: &mut i32, (lo, hi, step): (i32, i32, i32), unit: &str) -> bool {
        let (s, m) = (self.s, &self.s.m);
        let (mut done, mut show) = (false, if s.drag.get() == Drag::Slider(id) { s.drag_val.get() } else { *v });
        if !title.is_empty() { self.p.text(title, rc(PAD, self.y(), EDGE, self.y() + 24.), 0xeeeeee, 15.5, PLAIN); self.gap(24.) }
        if !desc.is_empty() { let h = text_height(desc, 13., EDGE - PAD); self.p.text(desc, rc(PAD, self.y() + 2., EDGE, self.y() + 2. + h), 0x979797, 13., WRAP); self.gap(h + 4.) }
        let (x0, x1, y) = (PAD + 9., EDGE - 84., self.y() + 17.);
        let (track, bx) = (rc(x0 - 9., y - 13., x1 + 9., y + 13.), rc(EDGE - 62., y - 14., EDGE, y + 14.));
        if self.hit(track) { if self.idle() { m.hand.set(true) } if m.pressed.get() { s.drag.set(Drag::Slider(id)); s.drag_val.set(*v); s.edit.set(0) } }
        if s.drag.get() == Drag::Slider(id) {
            let k = ((m.x.get() - x0) / (x1 - x0)).clamp(0., 1.);
            show = if k >= 1. { hi } else { (lo + (k * (hi - lo) as f32 / step as f32).round() as i32 * step).clamp(lo, hi) };
            s.drag_val.set(show);
            if m.released.get() { done = *v != show; *v = show; s.drag.set(Drag::No) }
        }
        let kx = x0 + (show.clamp(lo, hi) - lo) as f32 / (hi - lo) as f32 * (x1 - x0);
        self.p.round(rc(x0, y - 1., x1, y + 1.), 0x5c5c5c, 1.); self.p.round(rc(x0, y - 1.2, kx, y + 1.2), accent(), 1.); self.p.dot(kx, y, 7., accent(), 1.);
        if self.click(id + 1, bx) && s.edit.get() != id { s.edit.set(id); s.edit_text.borrow_mut().clear(); s.edit_done.set(false) }
        if s.edit.get() == id && s.edit_done.take() {
            let t = s.edit_text.borrow();
            let n = match t.split_once(':') { Some((a, b)) => number(a) * 60 + number(b), None => number(&t) };
            s.edit.set(0);
            if !t.is_empty() { let n = n.clamp(lo as i64, hi as i64) as i32; done = n != *v; *v = n; show = n }
        }
        let typing = s.edit.get() == id;
        let t = if typing { format!("{}|", s.edit_text.borrow()) } else if unit == "clock" { clock(show) } else { format!("{show}{unit}") };
        self.p.text(&t, bx, if typing { 0xffffff } else { 0xcfcfcf }, 14.5, CENTER);
        self.p.rect(rc(bx.left, bx.bottom, bx.right, bx.bottom + 1.), if typing { accent() } else { 0x6a6a6a });
        self.gap(48.);
        done
    }
    /// An open section sits in its own outlined card. Its height is only known after layout, so the drawing uses the height
    /// from the one before and is repeated once when that changes.
    fn section(&self, id: i32, name: &'static str, summary: &str) -> bool {
        let (s, p, open) = (self.s, &self.p, self.s.open.get() == name);
        let (x0, x1) = if open { (10., WIDTH - 10.) } else { (0., WIDTH) };
        if open {
            self.gap(10.);
            let (y, h) = (self.y(), s.sec_h.borrow().get(name).copied().unwrap_or(0.).max(52.));
            p.round(rc(x0, y, x1, y + h), 0x252525, 6.); p.round(rc(x0, y, x1, y + 52.), accent_over(0x252525, 0.1), 6.); p.rect(rc(x0, y + 40., x1, y + 52.), accent_over(0x252525, 0.1)); p.rect(rc(x0, y + 51., x1, y + 52.), accent_dim());
            p.outline(rc(x0, y, x1, y + h), accent(), 6., 1.2, 0.75);
            s.sec_top.set(y);
        }
        let y = self.y();
        let r = rc(x0, y, x1, y + 52.);
        if !open && self.hit(r) && self.idle() { p.rect(r, 0x242424) }
        if self.click(id, r) { s.open.set(if open { "" } else { name }); s.drop.set(""); s.edit.set(0); refresh() }
        p.text(name, rc(PAD, y, 180., y + 52.), if open { accent() } else { 0xf2f2f2 }, 16., Style { bold: open, ..PLAIN });
        p.text(summary, rc(150., y, EDGE - 28., y + 52.), if open { accent_over(0xa0a0a0, 0.22) } else { 0x8c8c8c }, 13., RIGHT);
        self.chevron(EDGE - 8., y + 26., 6., 3., open, if open { accent() } else { 0xb0b0b0 });
        self.gap(if open { 68. } else { 52. });
        open
    }
    fn end_section(&self) {
        self.gap(4.);
        let h = self.y() - self.s.sec_top.get();
        let old = self.s.sec_h.borrow_mut().insert(self.s.open.get(), h).unwrap_or(0.);
        if (h - old).abs() > 0.5 { refresh() }
        self.gap(10.);
    }
    fn button(&self, id: i32, t: &str, r: Rect, main: bool, enabled: bool) -> bool {
        let h = self.hit(r) && enabled;
        self.p.round(r, match (enabled, main, h) { (false, ..) => 0x2c2c2c, (_, true, true) => accent_hot(), (_, true, _) => accent(), (.., true) => 0x454545, _ => 0x343434 }, 3.);
        self.p.text(t, r, if !enabled { 0x7a7a7a } else if main { on_accent() } else { 0xeaeaea }, 14., Style { bold: main, ..CENTER });
        enabled && self.click(id, r)
    }
    fn caption(&self, t: &str, c: u32) { let h = text_height(t, 13., EDGE - PAD); self.p.text(t, rc(PAD, self.y(), EDGE, self.y() + h), c, 13., WRAP); self.gap(h + 14.) }
    fn note(&self, t: &str) { self.caption(t, 0x979797) }
    fn head(&self, t: &str) { self.p.text(t, rc(PAD, self.y(), EDGE, self.y() + 22.), 0xa0a0a0, 13.5, BOLD); self.gap(32.) }
    fn dropdown(&self, id: i32, title: &'static str, devs: &[Device], cur: &mut String) -> bool {
        let (s, p, mut changed) = (self.s, &self.p, false);
        p.text(title, rc(PAD, self.y(), EDGE, self.y() + 24.), 0xeeeeee, 15.5, PLAIN);
        self.gap(30.);
        let name = if cur.is_empty() { "Windows default" } else { devs.iter().find(|d| d.id == *cur).map_or("Not connected (using Windows default)", |d| &d.name) };
        let y = self.y();
        let r = rc(PAD, y, EDGE, y + 40.);
        p.round(r, if self.hit(r) { 0x454545 } else { 0x383838 }, 3.);
        p.text(name, rc(PAD + 12., y, EDGE - 34., y + 40.), 0xeaeaea, 14., PLAIN);
        self.chevron(EDGE - 18., y + 20., 5., 2.5, false, 0xc0c0c0);
        if self.click(id, r) { s.drop.set(if s.drop.get() == title { "" } else { title }); refresh() }
        self.gap(40.);
        if s.drop.get() == title { for i in 0..=devs.len() {
            let (did, dname) = if i == 0 { ("", "Windows default") } else { (devs[i - 1].id.as_str(), devs[i - 1].name.as_str()) };
            let y = self.y();
            let o = rc(PAD, y, EDGE, y + 36.);
            p.rect(o, if self.hit(o) { 0x3a3a3a } else { 0x2a2a2a });
            p.text(dname, rc(PAD + 12., y, EDGE - 12., y + 36.), if did == cur { accent() } else { 0xdadada }, 14., PLAIN);
            if self.click(id + 1 + i as i32, o) { if cur != did { *cur = did.into(); changed = true } s.drop.set("") }
            self.gap(36.);
        } }
        self.gap(18.);
        changed
    }
    /// A button showing the colour, which opens the picker below it. True when a new one has been chosen.
    fn color_row(&self, id: i32, title: &'static str, v: &mut u32) -> bool {
        const READY: [u32; 9] = [0xffb020, 0xff7043, 0xf05a78, 0xc07bff, 0x5b9dff, 0x2ec4e6, 0x3ecf8e, 0x76b900, 0xe0e0e0];
        let (s, p, m, old) = (self.s, &self.p, &self.s.m, *v);
        let (y, open, code) = (self.y(), s.drop.get() == title, |c: u32| format!("#{c:06X}"));
        let dragging = matches!(s.drag.get(), Drag::Shade | Drag::Hue);
        if !dragging && from_hsv(s.hsv.get()) != *v { s.hsv.set(to_hsv(*v)) }
        p.text(title, rc(PAD, y, 250., y + 34.), 0xeeeeee, 15.5, PLAIN);
        let r = rc(EDGE - 142., y, EDGE, y + 34.);
        p.round(r, if self.hit(r) && self.idle() { 0x454545 } else { 0x343434 }, 3.);
        p.dot(r.left + 19., y + 17., 8., from_hsv(s.hsv.get()), 1.); p.ring(r.left + 19., y + 17., 8., 0x808080, 1.);
        p.text(&code(from_hsv(s.hsv.get())), rc(r.left + 36., y, r.right - 28., y + 34.), 0xe2e2e2, 14., PLAIN);
        self.chevron(r.right - 16., y + 17., 5., 2.5, open, 0xc0c0c0);
        if self.click(id, r) { s.drop.set(if open { "" } else { title }); s.edit.set(0); refresh() }
        self.gap(if open { 50. } else { 46. });
        if !open { return false }

        let (y, step) = (self.y() + 12., (EDGE - PAD - 24.) / (READY.len() - 1) as f32);
        for (i, c) in READY.into_iter().enumerate() {
            let x = PAD + 12. + i as f32 * step;
            let b = rc(x - 14., y - 14., x + 14., y + 14.);
            p.dot(x, y, 10., c, 1.);
            if c == from_hsv(s.hsv.get()) { p.ring(x, y, 13., 0xffffff, 1.6) } else if self.hit(b) && self.idle() { p.ring(x, y, 13., 0x8a8a8a, 1.4) }
            if self.click(id + 1 + i as i32, b) { *v = c; s.hsv.set(to_hsv(c)); s.edit.set(0) }
        }
        let (sq, hue) = (rc(PAD, y + 28., EDGE, y + 168.), rc(PAD, y + 184., EDGE, y + 198.));
        for (area, d) in [(sq, Drag::Shade), (rc(PAD, hue.top - 5., EDGE, hue.bottom + 5.), Drag::Hue)] {
            if self.hit(area) { if self.idle() { m.hand.set(true) } if m.pressed.get() { s.drag.set(d); s.edit.set(0) } }
        }
        let (mut h, mut sat, mut lum) = s.hsv.get();
        let along = |x0: f32, x1: f32, x: f32| ((x - x0) / (x1 - x0)).clamp(0., 1.);
        match s.drag.get() {
            Drag::Shade => { sat = along(sq.left, sq.right, m.x.get()); lum = 1. - along(sq.top, sq.bottom, m.y.get()) }
            Drag::Hue => h = along(hue.left + 7., hue.right - 7., m.x.get()) * 5.999,
            _ => {}
        }
        if matches!(s.drag.get(), Drag::Shade | Drag::Hue) {
            s.hsv.set((h, sat, lum));
            set_accent(from_hsv((h, sat, lum))); refresh(); // everything follows while you drag
            if m.released.get() { *v = from_hsv((h, sat, lum)); s.drag.set(Drag::No) }
        }
        p.gradient(sq, &[(0xffffff, 1.), (from_hsv((h, 1., 1.)), 1.)], false, 4.); p.gradient(sq, &[(0, 0.), (0, 1.)], true, 4.);
        p.gradient(hue, &[0xff0000, 0xffff00, 0x00ff00, 0x00ffff, 0x0000ff, 0xff00ff, 0xff0000].map(|c| (c, 1.)), false, 7.);
        let knob = |x: f32, y: f32, c| { p.dot(x, y, 9., 0x101010, 0.55); p.dot(x, y, 8., 0xffffff, 1.); p.dot(x, y, 5.5, c, 1.) };
        knob(sq.left + sat * (sq.right - sq.left), sq.bottom - lum * (sq.bottom - sq.top), from_hsv((h, sat, lum)));
        knob(hue.left + 7. + h / 5.999 * (hue.right - hue.left - 14.), hue.top + 7., from_hsv((h, 1., 1.)));

        let y = hue.bottom + 18.;
        p.text("Color code", rc(PAD, y, 250., y + 28.), 0xeeeeee, 15.5, PLAIN);
        let (b, code_id) = (rc(EDGE - 92., y, EDGE, y + 28.), COLOR_CODE);
        if self.click(id + 20, b) && s.edit.get() != code_id { s.edit.set(code_id); s.edit_text.borrow_mut().clear(); s.edit_done.set(false) }
        if s.edit.get() == code_id && s.edit_done.take() {
            let t = s.edit_text.borrow();
            let long = if t.len() == 3 { t.chars().flat_map(|c| [c, c]).collect() } else { t.clone() };
            s.edit.set(0);
            if long.len() == 6 && let Ok(c) = u32::from_str_radix(&long, 16) { *v = c; s.hsv.set(to_hsv(c)) }
        }
        let typing = s.edit.get() == code_id;
        p.text(&if typing { format!("#{}|", s.edit_text.borrow()) } else { code(from_hsv(s.hsv.get())) }, b, if typing { 0xffffff } else { 0xcfcfcf }, 14.5, CENTER);
        p.rect(rc(b.left, b.bottom, b.right, b.bottom + 1.), if typing { accent() } else { 0x6a6a6a });
        s.y.set(y + 46.);
        let c = from_hsv(s.hsv.get());
        if readable(c) != c { self.note("Shown a little lighter in the overlay, so it stays easy to read.") }
        *v != old
    }
    /// `usual` is the default. It can be cleared if `clears`, and anything else can go back to it.
    fn hotkey_row(&self, id: i32, t: &str, k: &mut u32, usual: u32, clears: bool) -> bool {
        let (s, y, taking) = (self.s, self.y(), self.s.hk_row.get() == id);
        self.p.text(t, rc(PAD, y, 220., y + 34.), 0xeeeeee, 15., PLAIN);
        let (r, b) = (rc(262., y, EDGE, y + 34.), rc(224., y, 258., y + 34.));
        if *k != usual || (clears && usual != 0) {
            self.p.key_button(b, *k, usual, self.hit(b) && self.idle());
            if self.click(id + 500, b) { *k = if *k == usual { 0 } else { usual }; self.gap(46.); return true }
        }
        self.p.round(r, if taking { accent_over(0x181818, 0.15) } else if self.hit(r) { 0x454545 } else { 0x343434 }, 3.);
        self.p.text(&if taking { "Press a shortcut…".into() } else { hotkey_text(*k) }, r, if taking { accent() } else { 0xe2e2e2 }, 14., CENTER);
        if self.click(id, r) && !taking { s.hk_row.set(id); app::hotkeys(false) }
        self.gap(46.);
        if let Some((row, v)) = s.hk_done.get() && row == id { s.hk_done.set(None); if *k != v { *k = v; return true } }
        false
    }
    fn folder_row(&self, id: i32, t: &str, dir: &mut String) -> bool {
        let y = self.y();
        self.p.text(t, rc(PAD, y, 400., y + 24.), 0xeeeeee, 15.5, PLAIN);
        self.p.text(dir, rc(PAD, y + 24., EDGE - 110., y + 44.), 0x979797, 13., PLAIN);
        if self.button(id, "Change", rc(EDGE - 84., y + 6., EDGE, y + 38.), false, true) {
            let cur = dir.clone();
            after(move || { if let Some(mut r) = pick(Some(&cur)) { while r.len() > 3 && r.ends_with('\\') { r.pop(); } *s().picked.borrow_mut() = Some((id, r)) } refresh() });
        }
        self.gap(60.);
        let mine = self.s.picked.borrow().as_ref().is_some_and(|p| p.0 == id);
        if mine && let Some((_, r)) = self.s.picked.take() { let c = *dir != r; *dir = r; return c }
        false
    }
    /// The line above the version. The gear opens a setting on top of it, over the page if that is long, so nothing has to move.
    fn update_setting(&self, s: &mut Settings) {
        let (st, y) = (self.s, self.y());
        st.cover.set((0., 0.));
        if st.drop.get() != "Updates" { return self.line() }
        let top = y - 44. - text_height(WHEN, 13., EDGE - PAD - 64.) - 11.;
        self.p.rect(rc(8., top, WIDTH - 8., y + 1.), 0x1a1a1a);
        st.y.set(top); self.line(); self.gap(16.);
        if self.toggle(147, "Check for updates automatically", WHEN, s.auto_update) { s.auto_update = !s.auto_update; commit(s) }
        st.y.set(y);
        st.cover.set((top, y));
    }
    /// The version, what is known about newer ones, and a gear for the setting above it.
    fn version_row(&self) {
        use update::State::*;
        let (y, now) = (self.y() + 14., update::state());
        let gray = 0x8c8c8c;
        let (t, c) = match &now {
            _ if !update::available() => ("Updates aren't set up in this build".into(), gray),
            Unknown => (String::new(), gray), Checking => ("Looking for updates…".into(), gray), Latest => ("Up to date".into(), gray),
            New(r) => (format!("Version {} is available", r.version), accent()), Getting(k) if *k < 100 => (format!("Downloading…   {k} %"), accent()), Getting(_) => ("Installing…".into(), accent()), Failed(e) => (e.clone(), 0xd88a84),
        };
        let one = t.is_empty();
        self.p.text(&format!("Version {}", update::VERSION), rc(PAD, y, EDGE - 196., y + if one { 38. } else { 20. }), 0xeeeeee, 14.5, PLAIN);
        if !one { self.p.text(&t, rc(PAD, y + 20., EDGE - 196., y + 38.), c, 12.5, PLAIN) }
        let r = rc(EDGE - 150., y + 2., EDGE, y + 36.);
        if update::available() {
            let (g, open) = (rc(r.left - 38., r.top, r.left - 4., r.bottom), self.s.drop.get() == "Updates");
            if self.hit(g) { self.p.round(g, 0x343434, 3.) }
            self.p.icon(Icon::Gear, (g.left + g.right) / 2., (g.top + g.bottom) / 2., if open { accent() } else if self.hit(g) { 0xffffff } else { 0xa0a0a0 }, 1.);
            if self.click(146, g) { self.s.drop.set(if open { "" } else { "Updates" }); refresh() }
        }
        if let New(n) = now {
            if self.button(145, "Update", r, true, true) { after(move || if REC.active() { Toast::new(Sign::Warn, "Stop the recording first").post() } else { update::install(n) }) }
        } else if self.button(145, "Check for updates", r, false, update::available() && !matches!(now, Checking | Getting(_))) { after(|| update::check(true)) }
        self.gap(52.);
    }
    fn close_cross(&self) {
        let up = if self.s.view.get() == View::Main { self.s.scroll.get() } else { 0. };
        let x = rc(EDGE - 26., 18. - up, EDGE + 6., 46. - up);
        let (c, a, b) = (if self.hit(x) { 0xffffff } else { 0xa0a0a0 }, EDGE - 14., x.top + 9.);
        self.p.line(a, b, a + 10., b + 10., c, 1.6); self.p.line(a + 10., b, a, b + 10., c, 1.6);
        if self.click(1, x) { after(toggle) }
    }

    // ---- cards
    fn icon_button(&self, id: i32, f: Rect, i: Icon) -> bool { let h = self.hit(f); self.p.fill(f, if !h { 0x101010 } else if i == Icon::Trash { 0x7a221c } else { accent_dim() }, 3., 0.92); self.p.icon(i, (f.left + f.right) / 2., (f.top + f.bottom) / 2., 0xf0f0f0, 1.); self.click(id, f) }
    /// The thumbnail and its size, and how long the video is. Asks for it if it isn't loaded.
    fn picture(&self, c: &Recent) -> (Option<(ID2D1Bitmap, f32, f32)>, i32) {
        let (s, key) = (self.s, c.key());
        let mut pics = s.pics.borrow_mut();
        let Some(p) = pics.get_mut(&key) else { s.want.borrow_mut().push((key, c.path.clone())); return (None, 0) };
        p.used = s.frame.get();
        if p.bmp.is_none() && !p.img.px.is_empty() { p.bmp = make_bitmap(&self.p.rt, &p.img); p.img.px = Vec::new() }
        (p.bmp.clone().map(|b| (b, p.img.w as f32, p.img.h as f32)), p.sec)
    }
    fn card(&self, c: &Recent, r: Rect, id: i32, mini: bool) {
        let (s, p) = (self.s, &self.p);
        let pick = |a: f32, b: f32| if mini { a } else { b };
        let th = ((r.right - r.left) * 9. / 16.).floor();
        let t = rc(r.left, r.top, r.right, r.top + th);
        p.round(t, 0x262626, 3.);
        let (renaming, asking, shown) = (*s.rename.borrow() == c.path, *s.confirm.borrow() == c.path, preview::path() == c.path);
        let title = if shown { preview::draft() } else { None }.unwrap_or_else(|| c.title.clone()); // follows what is typed in the viewer
        let h = self.hit(r) && !renaming && !asking && self.idle();
        let (pic, sec) = self.picture(c);
        if let Some((b, w, h)) = pic {
            let want = 16. / 9.;
            let (sw, sh) = if w / h > want { (h * want, h) } else { (w, w / want) };
            p.bitmap(&b, t, if asking { 0.15 } else { 1. }, Some(rc((w - sw) / 2., (h - sh) / 2., (w + sw) / 2., (h + sh) / 2.)));
        }
        if sec != 0 && !asking { let l = clock(sec); let q = rc(t.left + 4., t.bottom - 21., t.left + 14. + text_width(&l, 11.5), t.bottom - 4.); p.fill(q, 0, 3., 0.7); p.text(&l, q, 0xf4f4f4, 11.5, CENTER) }
        let y1 = t.bottom + pick(3., 5.);
        let y2 = y1 + pick(17., 18.);
        if !renaming { p.text(&title, rc(r.left, y1, r.right, y1 + 19.), if shown { accent() } else { 0xdedede }, pick(12., 13.), PLAIN) }
        let kind = ["", "Clip", "Recording", "Screenshot"][c.kind];
        p.text(&if mini { format!("{kind} · {}", c.time) } else { format!("{kind}  ·  {}, {}", c.day, c.time) }, rc(r.left, y2, r.right, y2 + 18.), 0x8a8a8a, pick(11., 12.), PLAIN);
        if renaming { p.round(rc(r.left, y1 - 2., r.right, y1 + 20.), 0x101010, 2.); p.frame(rc(r.left + 0.5, y1 - 2.5, r.right - 0.5, y1 + 20.5), accent(), 1.); return }
        if asking {
            p.frame(t.inset(1.), RED, 2.);
            let (bh, gap, inset) = (pick(21., 28.), pick(3., 7.), pick(6., 18.));
            let top = t.top + (th - bh * 3. - gap * 2.) / 2.;
            let btn = |n: f32, k: i32, l: &str, a, b| { let y = top + n * (bh + gap); let q = rc(t.left + inset, y, t.right - inset, y + bh); p.round(q, if self.hit(q) { b } else { a }, 3.); p.text(l, q, 0xf4f4f4, pick(11.5, 14.), CENTER); self.click(id + k, q) };
            // Cancel sits where the bin icon was and the choices wait a moment, so a double click never deletes anything.
            let ready = now() - s.asked_at.get() > 4_000_000;
            let choose = |bin: Option<bool>| { s.confirm.borrow_mut().clear(); match bin { Some(bin) => { let p = c.path.clone(); after(move || remove(&p, bin)) } None => refresh() } };
            if btn(0., 6, "Cancel", 0x343434, 0x4a4a4a) && ready { choose(None) }
            if btn(1., 4, "Move to Recycle Bin", 0x343434, 0x4a4a4a) && ready { choose(Some(true)) }
            if btn(2., 5, "Delete permanently", 0x8f2a23, RED) && ready { choose(Some(false)) }
            return;
        }
        if h || shown { p.frame(t.inset(1.), accent(), 2.) }
        if !h { return }
        let (iw, ih, m, st) = (pick(23., 28.), pick(21., 26.), pick(4., 6.), pick(25., 32.));
        let at = |n: f32| rc(t.right - m - iw - n * st, t.top + m, t.right - m - n * st, t.top + m + ih);
        let (f, e, d) = (at(0.), at(1.), at(2.));
        let (del, ren, dir) = (self.icon_button(id + 3, d, Icon::Trash), self.icon_button(id + 2, e, Icon::Pencil), self.icon_button(id + 1, f, Icon::Folder));
        let g = rc(t.right - m - iw, t.bottom - m - ih, t.right - m, t.bottom - m);
        let copy = c.kind == 3 && self.icon_button(id + 7, g, if app::copied(&c.path) { Icon::Check } else { Icon::Copy });
        let on = self.hit(d) || self.hit(e) || self.hit(f) || (c.kind == 3 && self.hit(g));
        let path = c.path.clone();
        if del { *s.confirm.borrow_mut() = path; s.asked_at.set(now()); refresh() }
        else if ren { let at = rc(r.left + 4., y1, r.right - 4., y1 + 18.); after(move || begin_rename(&path, at)) }
        else if dir { after(move || open_path(&path, true)) }
        else if copy { after(move || app::copy_screenshot(&path)) }
        else if !on && self.click(id, r) { after(move || view(&path)) }
    }

    // ---- views
    fn back_arrow(&self) { let b = rc(PAD - 10., 16., PAD + 24., 48.); let c = if self.hit(b) { 0xffffff } else { 0xb8b8b8 }; self.p.line(PAD, 32., PAD + 16., 32., c, 1.8); self.p.path(&[(PAD + 7., 25.), (PAD, 32.), (PAD + 7., 39.)], c, 1.8); if self.click(20001, b) { after(|| go(View::Main)) } }
    fn search_box(&self) {
        let (p, q) = (&self.p, rc(PAD, 148., EDGE, 180.));
        p.round(q, 0x101010, 4.); p.outline(q, 0x4a4a4a, 4., 1., 1.);
        p.ring(PAD + 16., 162.5, 5., 0x9a9a9a, 1.5); p.line(PAD + 19.7, 166.2, PAD + 23.5, 170., 0x9a9a9a, 1.7);
        if self.click(20005, q) { after(|| { let b = s().find_box.get(); if !b.is_invalid() { focus(b) } }) }
        self.s.top.set(184.);
    }
    /// The part that scrolls. `f` gets where it starts.
    fn scrolling(&self, f: impl FnOnce(f32)) { let s = self.s; s.clip.set(s.top.get()); self.p.clip(rc(0., s.top.get(), WIDTH, s.height.get())); f(s.top.get() - s.scroll.get()); self.p.unclip(); s.clip.set(0.) }
    /// A row of a list, if it is in sight; true if it was clicked. Enter picks the first match, so that one is marked.
    fn list_row(&self, id: i32, y: f32, h: f32, first: bool) -> Option<bool> {
        if y > self.s.height.get() || y + h < self.s.top.get() { return None }
        let b = rc(PAD - 8., y, EDGE + 8., y + h);
        if self.hit(b) && self.idle() { self.p.round(b, 0x303030, 3.) } else if first && !self.s.query.borrow().is_empty() { self.p.round(b, 0x272727, 3.) }
        Some(self.click(id, b))
    }
    fn skip_frame(&self) {
        let (s, p, set) = (self.s, &self.p, settings());
        s.clip.set(0.);
        self.back_arrow();
        p.text("Skipped games", rc(PAD + 34., 18., 300., 46.), 0xffffff, 18., BOLD);
        self.close_cross();
        p.text(if set.desktop_capture { "Desktop capture is on, so everything is clipped and this list isn't used. Turn it off under Video to skip these games." } else { "Ticked games aren't clipped, which saves performance. You can still record and take screenshots in them." }, rc(PAD, 56., EDGE, 94.), if set.desktop_capture { 0xd9a441 } else { 0x979797 }, 13., WRAP);
        if self.button(20030, "Add a game that isn't listed", rc(PAD, 104., EDGE, 136.), false, true) { after(add_skip) }
        self.search_box();
        let (found, skip) = (s.found.borrow(), s.skip.borrow());
        self.scrolling(|o| {
            for (n, &i) in found.iter().enumerate() {
                let (y, Some((name, playing))) = (o + 4. + 28. * n as f32, skip.get(i)) else { break };
                let Some(clicked) = self.list_row(22000 + i as i32, y, 28., n == 0) else { continue };
                let (on, k) = (is_skipped(&set, name), rc(EDGE - 18., y + 6., EDGE - 2., y + 22.));
                p.text(name, rc(PAD + 4., y, EDGE - if *playing { 110. } else { 34. }, y + 28.), if on { accent() } else { 0xdcdcdc }, 13.5, Style { bold: on, ..PLAIN });
                if *playing { p.text("Running now", rc(EDGE - 110., y, EDGE - 30., y + 28.), 0x8c8c8c, 12., RIGHT) }
                if on { p.round(k, accent(), 3.); p.path(&[(k.left + 3.5, y + 14.5), (k.left + 6.8, y + 17.8), (k.left + 12.5, y + 10.8)], on_accent(), 2.) } else { p.outline(k, 0x7a7a7a, 3., 1.2, 1.) }
                if clicked { let n = name.clone(); after(move || flip_skip(&n)) }
            }
            s.content.set(12. + 28. * found.len() as f32);
            if found.is_empty() { p.text(if s.query.borrow().is_empty() { "No games yet. Add one above." } else { "No games match." }, rc(PAD, s.top.get() + 16., EDGE, s.top.get() + 42.), 0x979797, 14., CENTER) }
        });
    }
    fn gallery_frame(&self) {
        // Fixed part: title, game, type
        let (s, p, list, loaded) = (self.s, &self.p, self.s.view.get() == View::Games, self.s.loaded.get());
        let game = s.game.borrow().clone();
        s.clip.set(0.);
        self.back_arrow();
        p.text("Gallery", rc(PAD + 34., 18., 220., 46.), 0xffffff, 18., BOLD);
        let l = rc(EDGE - 126., 20., EDGE - 36., 44.);
        p.text("Open folder", l, if self.hit(l) { 0xffffff } else { accent() }, 13.5, RIGHT);
        if self.click(20002, l) { let mut d = settings().gallery_dir.clone(); if !game.is_empty() && game != NO_FOLDER { d = format!("{d}\\{game}") } after(move || open_path(&d, false)) }
        self.close_cross();
        let g = rc(PAD, 60., EDGE, 94.);
        p.round(g, if self.hit(g) { 0x3c3c3c } else { 0x2e2e2e }, 4.);
        if list { p.outline(g, accent(), 4., 1.2, 0.75) }
        let count = |n: usize| if loaded { n.to_string() } else { String::new() };
        p.text(if game.is_empty() { "All games" } else { &game }, rc(g.left + 12., g.top, g.right - 90., g.bottom), 0xf0f0f0, 14., PLAIN);
        p.text(&count(s.games.borrow().iter().find(|x| x.0 == game).map_or(0, |x| x.1)), rc(g.right - 90., g.top, g.right - 32., g.bottom), 0x9a9a9a, 13., RIGHT);
        self.chevron(g.right - 17., 77., 5., 2.5, list, if list { accent() } else { 0xc0c0c0 });
        if self.click(20003, g) { after(move || go(if list { View::Gallery } else { View::Games })) }
        let mut x = PAD;
        for (i, (name, w)) in [("All", 76.), ("Clips", 98.), ("Recordings", 126.), ("Screenshots", 132.)].into_iter().enumerate() {
            let (b, on) = (rc(x, 102., x + w, 130.), s.kind.get() == i);
            x += w;
            p.rect(b, if on { accent_over(0x252525, 0.1) } else if self.hit(b) { 0x343434 } else { 0x242424 });
            if on { p.rect(rc(b.left, b.bottom - 2., b.right, b.bottom), accent()) }
            p.text(&if loaded { format!("{name}  {}", s.counts.get()[i]) } else { name.into() }, b, if on { accent() } else { 0xc8c8c8 }, 12.5, Style { bold: on, ..CENTER });
            if self.click(20010 + i as i32, b) { after(move || { s.kind.set(i); s.saved[View::Gallery as usize].set(0.); arrange(); if list { go(View::Gallery) } else { s.scroll.set(0.) } }) }
        }
        s.top.set(140.);
        p.rect(rc(PAD, 139., EDGE, 140.), 0x343434);
        if list { self.search_box() }
        // Scrolling part
        self.scrolling(|o| if list {
            let (found, games) = (s.found.borrow(), s.games.borrow());
            for (n, &i) in found.iter().enumerate() {
                let (y, Some((name, count))) = (o + 4. + 26. * n as f32, games.get(i)) else { break };
                let Some(clicked) = self.list_row(21000 + i as i32, y, 26., n == 0) else { continue };
                let on = *name == game;
                p.text(if name.is_empty() { "All games" } else { name }, rc(PAD + 4., y, EDGE - 60., y + 26.), if on { accent() } else { 0xdcdcdc }, 13.5, Style { bold: on, ..PLAIN });
                p.text(&count.to_string(), rc(EDGE - 60., y, EDGE - 4., y + 26.), if on { accent() } else { 0x8c8c8c }, 12.5, RIGHT);
                if clicked { let n = name.clone(); after(move || pick_game(&n)) }
            }
            s.content.set(12. + 26. * found.len() as f32);
            if found.is_empty() { p.text("No games match.", rc(PAD, o + 16., EDGE, o + 42.), 0x979797, 14., CENTER) }
        } else {
            let (all, show) = (s.recents.borrow(), s.show.borrow());
            for r in s.rows.borrow().iter() {
                let y = o + r.y;
                if y > s.height.get() { break }
                if y + CARD_H < s.top.get() { continue }
                if r.n == 0 { p.text(&all[show[r.first]].day, rc(PAD, y, EDGE, y + 22.), 0xa8a8a8, 13.5, BOLD) }
                for k in 0..r.n { let cx = PAD + k as f32 * (COL + 10.); self.card(&all[show[r.first + k]], rc(cx, y, cx + COL, y + CARD_H - 8.), 100000 + (r.first + k) as i32 * 10, true) }
            }
            s.content.set(if show.is_empty() { 0. } else { s.gallery_h.get() });
            if show.is_empty() { p.text(if loaded { "Nothing here yet." } else { "Loading…" }, rc(PAD, o + 24., EDGE, o + 50.), 0x979797, 14., CENTER) }
        });
    }
    /// The scroll bar gets the mouse before anything under it does.
    fn bar_input(&self) {
        let (s, m) = (self.s, &self.s.m);
        let (view, content) = (s.height.get() - s.top.get(), s.content.get());
        let (th, lim) = ((view * view / content.max(1.)).max(40.), content - view);
        if lim <= 0. { if s.drag.get() == Drag::Bar { s.drag.set(Drag::No) } return }
        let (y, my) = (s.top.get() + s.scroll.get() / lim * (view - th), m.y.get());
        if m.pressed.get() && self.idle() && s.hk_row.get() == 0 && self.over_bar() { s.drag.set(Drag::Bar); s.grab.set(if my >= y && my < y + th { my - y } else { th / 2. }); end_rename(true) }
        if s.drag.get() == Drag::Bar { s.scroll.set(((my - s.grab.get() - s.top.get()) / (view - th)).clamp(0., 1.) * lim); m.pressed.set(false); if m.released.replace(false) { s.drag.set(Drag::No); m.active.set(0) } }
    }
    fn over_bar(&self) -> bool { let m = &self.s.m; m.x.get() >= WIDTH - 12. && m.x.get() < WIDTH && m.y.get() >= self.s.top.get() }
    fn bar(&self) {
        let s = self.s;
        let view = s.height.get() - s.top.get();
        let lim = s.content.get() - view;
        if lim <= 0. { return }
        let (th, held) = ((view * view / s.content.get()).max(40.), s.drag.get() == Drag::Bar);
        let (y, hot) = (s.top.get() + (s.scroll.get() / lim).min(1.) * (view - th), held || self.over_bar());
        self.p.round(rc(WIDTH - if hot { 8. } else { 5. }, y + 2., WIDTH - 2., y + th - 2.), if held { accent() } else if hot { 0x7a7a7a } else { 0x4c4c4c }, 2.);
    }
    fn frame(&self) {
        let s = self.s;
        s.m.hand.set(false); s.clip.set(0.); s.frame.set(s.frame.get() + 1);
        self.p.clear(0x1a1a1a, 1.);
        self.bar_input();
        match s.view.get() { View::Main => self.main_frame(), View::Skip => self.skip_frame(), _ => self.gallery_frame() }
        self.bar();
        self.p.rect(rc(WIDTH - 1., 0., WIDTH, s.height.get()), 0x343434);
    }

    fn main_frame(&self) {
        let (st, p) = (self.s, &self.p);
        let mut s = (*settings()).clone();
        let pair = (EDGE - PAD - 14.) / 2.;
        st.top.set(0.); st.y.set(-st.scroll.get());
        // Header
        self.gap(18.);
        p.replay_icon(PAD + 11., self.y() + 14., 13., accent());
        p.text("simple clips", rc(PAD + 32., self.y(), 200., self.y() + 28.), 0xffffff, 18., BOLD);
        self.close_cross();
        self.gap(46.);
        if st.full.get() {
            let t = "Your game was minimized: the overlay only shows over games in borderless fullscreen or a window. Esc goes back to the game.";
            let (y, h) = (self.y(), text_height(t, 13.5, EDGE - PAD - 32.) + 24.);
            p.rect(rc(PAD, y, EDGE, y + h), accent_over(0x1b1b1b, 0.12));
            p.rect(rc(PAD, y, PAD + 5., y + h), accent());
            p.text(t, rc(PAD + 19., y + 12., EDGE - 13., y + h - 12.), 0xf0f0f0, 13.5, WRAP);
            self.gap(h + 20.);
        }
        // Recent clips. All three stand on the same baseline, though their sizes differ.
        let y = self.y();
        p.text("Recent", rc(PAD, y, 86., y + 24.), 0xf2f2f2, 16., PLAIN);
        let a = rc(PAD + 62., y + 1.2, PAD + 136., y + 25.2);
        p.round(a, if self.hit(a) { 0x454545 } else { 0x303030 }, 12.);
        p.text("Show all", a, accent(), 13., CENTER);
        if self.click(3, a) { after(|| { st.saved[View::Gallery as usize].set(0.); arrange(); go(View::Gallery) }) }
        let l = rc(EDGE - 90., y + 1., EDGE, y + 25.);
        p.text("Open folder", l, if self.hit(l) { 0xffffff } else { accent() }, 13.5, RIGHT);
        if self.click(2, l) { let d = s.gallery_dir.clone(); after(move || { ensure_dir(&d); open_path(&d, false) }) }
        self.gap(34.);
        let list: Vec<_> = st.recents.borrow().iter().take(4).cloned().collect();
        if st.loaded.get() && list.is_empty() { self.note("Clips, recordings and screenshots show up here.") } else {
            let (h, n) = (pair * 9. / 16. + 50., if st.loaded.get() { list.len() } else { 4 });
            for i in 0..n {
                let (x, y) = (PAD + (i & 1) as f32 * (pair + 14.), self.y() + (i / 2) as f32 * h);
                match list.get(i) { Some(c) if st.loaded.get() => self.card(c, rc(x, y, x + pair, y + h - 10.), 300 + i as i32 * 10, false), _ => p.round(rc(x, y, x + pair, y + pair * 9. / 16.), 0x262626, 3.) }
            }
            self.gap(n.div_ceil(2) as f32 * h);
        }
        self.gap(4.); self.line(); self.gap(20.);
        // Instant Replay
        let tg = target();
        let skipped = s.replay_on && !s.desktop_capture && tg.game && !REC.active() && is_skipped(&s, &tg.name);
        let key = hotkey_text(s.hk_toggle);
        if self.toggle(10, "Instant Replay", &if skipped { format!("Paused: {} is a skipped game", tg.name) } else if s.replay_on { format!("Keeping the last {}   ·   {key}", clock(s.length_sec)) } else { format!("Off   ·   {key}") }, s.replay_on) { let on = !s.replay_on; after(move || app::set_replay(on)) }
        if self.button(12, &format!("Save clip   ({})", hotkey_text(s.hk_save)), rc(PAD, self.y(), EDGE, self.y() + 38.), true, s.replay_on) { after(app::save_clip) }
        self.gap(46.);
        let (y, rec) = (self.y(), REC.active());
        let (a, b) = (rc(PAD, y, PAD + pair, y + 50.), rc(PAD + pair + 14., y, EDGE, y + 50.));
        let two = |r: Rect, t: &str, k: u32, c, kc| { p.round(r, c, 3.); p.text(t, rc(r.left, r.top + 5., r.right, r.top + 27.), 0xf0f0f0, 14.5, Style { align: 1, ..BOLD }); p.text(&hotkey_text(k), rc(r.left, r.top + 26., r.right, r.top + 44.), kc, 12., CENTER) };
        let gray = |r| if self.hit(r) { 0x454545 } else { 0x343434 };
        if rec { two(a, &format!("Stop   {}", clock(((now() - REC.started_at()) / HNS) as i32)), s.hk_record, if self.hit(a) { 0x9c2e26 } else { 0x7a221c }, 0xe0b5b1) } else { two(a, "Record", s.hk_record, gray(a), 0x9a9a9a) }
        two(b, "Screenshot", s.hk_shot, gray(b), 0x9a9a9a);
        if self.click(14, a) { after(app::toggle_recording) }
        if self.click(16, b) { after(app::save_screenshot) }
        self.gap(70.); self.line();

        const SHAPES: [&str; 5] = ["Off", "16:9", "16:10", "21:9", "4:3"];
        const HEIGHTS: [i32; 5] = [0, 720, 1080, 1440, 2160];
        const SIZES: [&str; 5] = ["In-game", "720p HD", "1080p HD", "1440p QHD", "2160p 4K"];
        const RATES: [i32; 3] = [30, 60, 120];
        const CODECS: [&str; 3] = ["AV1", "HEVC", "H.264"];
        const NOISE: [&str; 3] = ["Off", "Standard", "Strong"];
        let size = |h: i32| if h != 0 { format!("{h}p") } else { "Screen size".into() };
        let screens = unsafe { GetSystemMetrics(SM_CMONITORS) }.min(8);
        let names: Vec<String> = std::iter::once("Follow the game".into()).chain((1..=screens).map(|i| format!("Display {i}"))).chain((screens > 1).then(|| "All screens".into())).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        macro_rules! switch { ($id:expr, $t:expr, $d:expr, $f:ident) => { if self.toggle($id, $t, $d, s.$f) { s.$f = !s.$f; commit(&s) } } }
        macro_rules! slide { ($id:expr, $t:expr, $d:expr, $f:ident, $r:expr, $u:expr) => { if self.slider($id, $t, $d, &mut s.$f, $r, $u) { commit(&s) } } }
        macro_rules! choose { ($id:expr, $t:expr, $o:expr, $f:ident) => { let v = self.choice($id, $t, $o, s.$f); if v != s.$f { s.$f = v; commit(&s) } } }
        const PERCENT: (i32, i32, i32) = (0, 100, 1);

        if self.section(9001, "Video", &format!("{} · {} FPS · {} · {} Mbps", size(s.height), s.fps, CODECS[s.codec as usize], s.bitrate)) {
            switch!(20, "Desktop capture", "Turn off to record only while a game is running", desktop_capture);
            {
                let (n, y) = (skipped_games(&s).len(), self.y());
                let q = rc(PAD - 8., y - 7., EDGE + 8., y + 51.);
                let h = self.hit(q) && self.idle();
                if h { p.round(q, 0x333333, 4.) }
                p.text("Skipped games", rc(PAD, y, 260., y + 24.), 0xeeeeee, 15.5, PLAIN);
                p.text(if s.desktop_capture { "Only used while Desktop capture is off" } else { "Not clipped, to save performance" }, rc(PAD, y + 24., 330., y + 44.), 0x979797, 13., PLAIN);
                p.text(&match n { 0 => "None".into(), 1 => "1 game".into(), n => format!("{n} games") }, rc(260., y, EDGE - 22., y + 44.), if n > 0 && !s.desktop_capture { accent() } else { 0x9a9a9a }, 13.5, RIGHT);
                p.path(&[(EDGE - 10., y + 16.), (EDGE - 4., y + 22.), (EDGE - 10., y + 28.)], if h { 0xffffff } else { 0xb0b0b0 }, 1.8);
                if self.click(17, q) { after(|| go(View::Skip)) }
                self.gap(62.);
            }
            slide!(22, "Instant Replay length", "Records up to 20 minutes", length_sec, (15, 1200, 15), "clock");
            let q = self.choice(26, "Quality", &["Low", "Medium", "High", "Custom"], s.quality);
            if q != s.quality { s.quality = q; s.bitrate = s.preset_bitrate(); commit(&s) }
            let i = HEIGHTS.iter().position(|h| *h == s.height).unwrap_or(2) as i32;
            let v = self.choice(30, "Resolution", &SIZES, i);
            if v != i { s.height = HEIGHTS[v as usize]; s.bitrate = s.preset_bitrate(); commit(&s) }
            let i = RATES.iter().position(|f| *f == s.fps).map_or(-1, |i| i as i32);
            let v = self.choice(34, "Frame rate", &["30 FPS", "60 FPS", "120 FPS"], i);
            if v != i { s.fps = RATES[v.max(0) as usize]; s.bitrate = s.preset_bitrate(); commit(&s) }
            choose!(38, "Codec", &CODECS, codec);
            if s.codec != H264 { self.note(if s.codec == AV1 { "Install AV1 codec to playback video in certain media players" } else { "Install HEVC codec to playback video in certain media players" }) }
            choose!(54, "Stretch to fill", &SHAPES, aspect);
            self.note(&if s.aspect != 0 { format!("Always fills a {} frame, so games on a stretched resolution have no black bars.", SHAPES[s.aspect as usize]) } else { "Keeps the game's shape and adds black bars when it doesn't fit.".into() });
            if self.slider(42, "Bit rate (Mbps)", "", &mut s.bitrate, (1, 50, 1), "") { s.quality = Q_CUSTOM; commit(&s) }
            if screens > 1 { let i = s.display.min(screens); let v = self.choice(46, "Screen", &names[..=screens as usize], i); if v != i { s.display = v; commit(&s) } }
            switch!(50, "Record mouse cursor", "", cursor);
            if self.toggle(56, "Show overlay in video and screen shares", "The overlay and notifications also appear in your videos.\nOthers see them in screen shares too, such as on Discord.", s.overlay) { s.overlay = !s.overlay; commit(&s) }
            self.caption(if REC.active() { "Recording now. Changes to picture or codec apply once it stops." } else { "Used for Instant Replay and recordings. Changing the picture or codec starts a new replay buffer." }, 0x8a8a8a);
            self.end_section();
        }
        self.line();
        if self.section(9002, "Screenshots", &format!("{} · {}", if s.shot_format != 0 { "JPG" } else { "PNG" }, size(s.shot_height))) {
            choose!(400, "Format", &["PNG", "JPG"], shot_format);
            if s.shot_format == 1 { slide!(404, "JPG quality", "", shot_jpg_quality, (50, 100, 1), " %") }
            let i = HEIGHTS.iter().position(|h| *h == s.shot_height).unwrap_or(0) as i32;
            let v = self.choice(408, "Resolution", &SIZES, i);
            if v != i { s.shot_height = HEIGHTS[v as usize]; commit(&s) }
            if screens > 1 { let i = if s.shot_display < 0 { screens + 1 } else { s.shot_display.min(screens) }; let v = self.choice(412, "Screen", &names, i); if v != i { s.shot_display = if v > screens { -1 } else { v }; commit(&s) } }
            if s.shot_display < 0 { self.note("One wide image of every screen, always at full size.") } else {
                choose!(416, "Stretch to fill", &SHAPES, shot_aspect);
                self.note(&if s.shot_aspect != 0 { format!("Screenshots of a stretched resolution come out in {}.", SHAPES[s.shot_aspect as usize]) } else { "Keeps the exact shape the game renders in.".into() });
            }
            switch!(420, "Include mouse cursor", "", shot_cursor);
            switch!(424, "Show overlay in screenshots", "The overlay and notifications also appear in screenshots", shot_overlay);
            switch!(422, "Copy to clipboard", "Also puts each screenshot on the clipboard", shot_clipboard);
            self.end_section();
        }
        self.line();
        { // Quick mic toggle
            let (y, on) = (self.y(), s.mic_on);
            let r = rc(0., y, WIDTH, y + 52.);
            if self.hit(r) && self.idle() { p.rect(r, 0x242424) }
            p.text("Microphone", rc(PAD, y, 200., y + 52.), 0xf2f2f2, 16., PLAIN);
            p.mic_icon(EDGE - 66., y + 26., 10., if on { accent() } else { 0x9a9a9a }, !on);
            self.switch(EDGE - 40., y + 26., on);
            if self.click(60, r) { after(move || app::set_mic(!on, false)) }
            self.gap(52.);
        }
        self.line();
        if self.section(9003, "Audio", &format!("Noise suppression: {}", NOISE[s.ns_mode as usize])) {
            self.head("System sounds");
            if self.dropdown(200, "Speakers", &st.speakers.borrow(), &mut s.sys_device) { commit(&s) }
            slide!(70, "Volume", "", sys_volume, PERCENT, " %");
            switch!(152, "Game sound only", "Leaves out Discord, music and other apps while a game is running", game_sound_only);
            self.line(); self.gap(18.); self.head("Microphone");
            if self.dropdown(240, "Source", &st.mics.borrow(), &mut s.mic_device) { commit(&s) }
            slide!(74, "Volume", "Only changes your clips. Windows' mic level stays as it is.", mic_volume, PERCENT, " %");
            slide!(78, "Boost", "", mic_boost, PERCENT, " %");
            choose!(82, "Noise suppression", &NOISE, ns_mode);
            self.note(match s.ns_mode { NS_OFF => "Records the microphone exactly as it is.", NS_STANDARD => "Removes keyboard, fan and background noise from your voice.", _ => "Removes background noise and goes fully silent when you aren't talking." });
            if s.ns_mode != NS_OFF { slide!(86, "Suppression strength", "", ns_strength, PERCENT, " %") }
            if s.ns_mode == NS_STRONG { slide!(90, "Voice gate", "Higher needs clearer speech before the mic opens", ns_gate, PERCENT, " %") }
            let (y, ok) = (self.y(), AUDIO.mic_ok.load(Relaxed));
            p.text("Input level", rc(PAD, y, 200., y + 24.), 0xeeeeee, 15.5, PLAIN);
            p.text(if !s.mic_on { "Microphone is off" } else if !ok { "No microphone signal" } else if s.ns_mode != 0 && AUDIO.mic_voice() > 0.5 { "Voice detected" } else { "" }, rc(200., y, EDGE, y + 24.), if s.mic_on && ok { accent() } else { 0x979797 }, 13., RIGHT);
            let (y, k) = (y + 32., if s.mic_on { ((20. * AUDIO.mic_level().max(1e-4).log10() + 60.) / 60.).clamp(0., 1.) } else { 0. });
            p.round(rc(PAD, y, EDGE, y + 8.), 0x383838, 4.);
            if k > 0.02 { p.round(rc(PAD, y, PAD + (EDGE - PAD) * k, y + 8.), if k > 0.95 { RED } else { accent() }, 4.) }
            self.gap(56.);
            let ts = AUDIO.test.load(Relaxed);
            if self.button(94, match ts { 1 => "Recording, say something…", 2 => "Playing back…", _ => "Test microphone (5 seconds)" }, rc(PAD, self.y(), EDGE, self.y() + 36.), false, s.mic_on && ts == 0) { AUDIO.start_mic_test() }
            self.gap(54.); self.line(); self.gap(18.); self.head("Audio tracks");
            let t = self.choice(96, "Format", &["Single track", "Separate tracks"], s.separate_tracks as i32);
            if t != s.separate_tracks as i32 { s.separate_tracks = t != 0; commit(&s) }
            self.note(if s.separate_tracks { "Saves system sounds and microphone as two tracks. Most players only play the first." } else { "Creates one audio track that combines system sounds and microphone audio" });
            self.end_section();
        }
        self.line();
        if self.section(9004, "Disk", &if st.loaded.get() { format!("{:.1} GB used", st.bytes.get() as f64 / 1073741824.) } else { String::new() }) {
            if self.toggle(110, "Disk space limit", "Stops saving new files once the gallery reaches the limit. Nothing is ever deleted for you.", s.disk_limit_on) {
                s.disk_limit_on = !s.disk_limit_on;
                if s.disk_limit_on && st.loaded.get() { s.disk_limit_gb = s.disk_limit_gb.max((st.bytes.get() / 5368709120) as i32 * 5 + 50) } // never start out already full
                commit(&s);
            }
            if s.disk_limit_on { slide!(112, "Limit (GB)", "", disk_limit_gb, (5, 2000, 5), "") }
            if self.folder_row(120, "Temporary files location", &mut s.temp_dir) { commit(&s) }
            if self.folder_row(122, "Gallery location", &mut s.gallery_dir) { commit(&s) }
            self.end_section();
        }
        self.line();
        if self.section(9005, "Shortcuts", &if s.hk_sidebar != 0 { format!("{} opens the overlay", hotkey_text(s.hk_sidebar)) } else { "No shortcut opens the overlay".into() }) {
            let (y, d) = (self.y(), defaults());
            let l = rc(PAD, y - 2., PAD + text_width("Restore defaults", 13.) + 2., y + 18.);
            p.text("Restore defaults", l, if self.hit(l) { 0xffffff } else { accent() }, 13., PLAIN);
            if self.click(650, l) { (s.hk_save, s.hk_sidebar, s.hk_toggle, s.hk_mic, s.hk_record, s.hk_shot) = (d.hk_save, d.hk_sidebar, d.hk_toggle, d.hk_mic, d.hk_record, d.hk_shot); commit(&s) }
            self.gap(30.);
            for (id, t, k) in [(132, "Open overlay", 1), (130, "Save clip", 0), (138, "Record start/stop", 2), (144, "Screenshot", 3), (134, "Instant Replay on/off", 4), (136, "Microphone on/off", 5)] {
                let (f, usual) = match k { 0 => (&mut s.hk_save, d.hk_save), 1 => (&mut s.hk_sidebar, d.hk_sidebar), 2 => (&mut s.hk_record, d.hk_record), 3 => (&mut s.hk_shot, d.hk_shot), 4 => (&mut s.hk_toggle, d.hk_toggle), _ => (&mut s.hk_mic, d.hk_mic) };
                if self.hotkey_row(id, t, f, usual, k != 1) { commit(&s) }
            }
            self.note("Click a shortcut, then press the new keys. Backspace clears it, Esc cancels.");
            self.end_section();
        }
        self.line();
        if self.section(9006, "General", "Accent color, sounds, animations") {
            if self.color_row(150, "Accent color", &mut s.accent) { commit(&s) }
            switch!(151, "Sound effects", "Play with notifications, but aren't recorded in clips", sounds);
            switch!(140, "Show animations", "Slides the overlay and notifications in and out", animations);
            self.note("The overlay can only show over games in borderless fullscreen or a window. In Fullscreen, opening it minimizes the game, and notifications go to your second monitor.");
            self.end_section();
        }
        self.line();
        // Footer: ends the page, and sits at the bottom of the screen when the page is shorter than that
        st.y.set((self.y() + 20.).max(st.height.get() - st.scroll.get() - 118.));
        self.update_setting(&mut s);
        self.version_row();
        let (mut at, mut on) = st.autostart.get();
        if now() - at > 2 * HNS { (at, on) = (now(), app::autostart()) }
        let ty = self.y() + 33.;
        self.switch(PAD, ty, on);
        p.text("Start with Windows", rc(PAD + 50., ty - 14., PAD + 210., ty + 14.), 0xeeeeee, 14.5, PLAIN);
        if self.click(141, rc(PAD, ty - 17., PAD + 210., ty + 17.)) { on = !on; app::set_autostart(on) }
        st.autostart.set((at, on));
        if self.button(142, "Quit simple clips", rc(EDGE - 150., ty - 17., EDGE, ty + 17.), false, true) { after(|| send(Cmd::Quit)) }
        self.gap(66.);
        st.content.set(self.y() + st.scroll.get());
    }
}
fn make_canvas(h: HWND, height: i32) -> Result<Canvas> { unsafe {
    let make = |kind| { let mut d = None; D3D11CreateDevice(None, kind, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut d), None, None)?; d.ok_or(Error::from(E_POINTER)) };
    let d = make(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| make(D3D_DRIVER_TYPE_WARP))?;
    Canvas::new(&d, h, px(WIDTH), height, s().scale.get())
} }
fn render() {
    let (s, mut r) = (s(), RECT::default());
    let h = s.h.get();
    if h.is_invalid() { return }
    unsafe { _ = GetClientRect(h, &mut r) };
    if r.right <= 0 { return }
    if s.canvas.borrow().is_none() {
        match make_canvas(h, r.bottom) { Ok(c) => *s.canvas.borrow_mut() = Some(c), Err(e) => return log!("overlay: setup failed {}", Hr(&e)) }
        s.pics.borrow_mut().clear();
    }
    let ok = s.canvas.borrow().as_ref().is_some_and(|c| (|| unsafe {
        let p = Paint::new(&c.rt)?;
        c.rt.BeginDraw();
        Ui { p, s }.frame();
        c.rt.EndDraw(None, None)?;
        c.show((r.right - px(WIDTH)) as f32) // slides in with its right edge first
    })().is_ok());
    if !ok { s.canvas.take(); s.pics.borrow_mut().clear(); refresh() }
    fetch_pictures();
    let lim = (s.content.get() - (s.height.get() - s.top.get())).max(0.);
    if s.scroll.get() > lim { s.scroll.set(lim); refresh() }
    s.m.drawn();
    let f = s.after.take();
    if let Some(f) = f { f(); refresh() }
}

// ---- recents -----------------------------------------------------------------
fn when(t: u64) -> (String, String) { unsafe {
    let (mut u, mut l, n) = (SYSTEMTIME::default(), SYSTEMTIME::default(), GetLocalTime());
    _ = FileTimeToSystemTime(&FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 }, &mut u);
    _ = SystemTimeToTzSpecificLocalTime(None, &u, &mut l);
    let mut b = [0u16; 80];
    GetTimeFormatEx(None, TIME_NOSECONDS, Some(&l), None, Some(&mut b));
    let time = text(&b);
    let noon = |d: &SYSTEMTIME| { let mut f = FILETIME::default(); _ = SystemTimeToFileTime(&SYSTEMTIME { wYear: d.wYear, wMonth: d.wMonth, wDay: d.wDay, wHour: 12, ..Default::default() }, &mut f); (f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64 };
    let day = match (noon(&n) - noon(&l)) / 864_000_000_000 {
        0 => "Today".into(), 1 => "Yesterday".into(),
        _ => { let mut b = [0u16; 80]; GetDateFormatEx(None, ENUM_DATE_FORMATS_FLAGS(0), Some(&l), if l.wYear == n.wYear { w!("dddd, MMMM d") } else { w!("MMMM d, yyyy") }, Some(&mut b), None); text(&b) }
    };
    (day, time)
} }
/// Every picture and video in the folder with its date, and the size of everything in it.
fn walk(dir: &str, depth: i32, skip: &str, out: &mut Vec<(u64, String)>, bytes: &mut u64) { unsafe {
    let mut f = WIN32_FIND_DATAW::default();
    let Ok(h) = FindFirstFileExW(&w(&format!("{dir}\\*")), FindExInfoBasic, &mut f as *mut _ as _, FindExSearchNameMatch, None, FIND_FIRST_EX_LARGE_FETCH) else { return };
    loop {
        let n = text(&f.cFileName);
        if n != "." && n != ".." {
            let p = format!("{dir}\\{n}");
            if f.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 { if depth < 3 && by_name(&p, skip).is_ne() && f.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 { walk(&p, depth + 1, skip, out, bytes) } }
            else {
                *bytes += (f.nFileSizeHigh as u64) << 32 | f.nFileSizeLow as u64;
                if !n.starts_with('~') && (split_ext(&n).1.eq_ignore_ascii_case(".mp4") || is_image(&n)) { out.push(((f.ftLastWriteTime.dwHighDateTime as u64) << 32 | f.ftLastWriteTime.dwLowDateTime as u64, p)) }
            }
        }
        if FindNextFileW(h, &mut f).is_err() { break }
    }
    _ = FindClose(h);
} }
pub fn gallery_bytes() -> u64 { let (s, mut v, mut b) = (settings(), vec![], 0); walk(&s.gallery_dir, 0, &s.temp_dir, &mut v, &mut b); b }

/// The gallery changed on disk.
pub fn recents_changed() {
    if s().h.get().is_invalid() { return }
    let (turn, s) = (TURN.fetch_add(1, SeqCst) + 1, settings());
    std::thread::spawn(move || {
        let (t0, mut v, mut bytes) = (now(), vec![], 0);
        walk(&s.gallery_dir, 0, &s.temp_dir, &mut v, &mut bytes);
        v.sort_by(|a, b| b.cmp(a));
        let list: Vec<_> = v.into_iter().map(|(t, path)| {
            let ((day, time), n) = (when(t), file_of(&path));
            let game = match path.get(s.gallery_dir.len() + 1..).and_then(|r| r.split_once('\\')) { Some((g, _)) => g.to_string(), None => NO_FOLDER.into() };
            let kind = if is_image(n) { K_SHOT } else if auto_clip(n) || tagged_clip(&path) { K_CLIP } else { K_RECORDING };
            // Automatic names repeat the folder and date, so show the game; a name you typed is shown as is.
            let (folder, stem) = (file_of(dir_of(&path)), split_ext(n).0);
            let automatic = stem.strip_prefix(folder).is_some_and(|r| r.starts_with(" 20") || r.starts_with(" Screenshot "));
            let title = if automatic { folder } else { stem }.to_string();
            Recent { title, game, day, time, kind, t, path }
        }).collect();
        if app::testing() { log!("gallery: {} files in {:.0} ms", list.len(), (now() - t0) as f64 / 1e4) }
        if turn == TURN.load(SeqCst) { post_box(main_window(), WM_APP_RECENTS, 0, Box::new(Recents { turn, list, bytes })) }
    });
}
pub fn on_recents(m: Box<Recents>) {
    let s = s();
    if s.h.get().is_invalid() || m.turn != TURN.load(SeqCst) { return }
    *s.recents.borrow_mut() = m.list.into_iter().map(Rc::new).collect();
    s.bytes.set(m.bytes); s.loaded.set(true);
    arrange(); refresh();
}
fn load_picture(path: &str, size: i32) -> (Image, i32) { unsafe {
    let Ok(it) = SHCreateItemFromParsingName::<_, _, IShellItem2>(&w(path), None) else { return Default::default() };
    let sec = it.GetUInt64(&PKEY_Media_Duration).map_or(0, |d| ((d + 50_000) / 10_000_000) as i32);
    let mut img = Image::default();
    if let Ok(b) = it.cast::<IShellItemImageFactory>().and_then(|f| f.GetImage(SIZE { cx: size, cy: size }, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK)) {
        let mut bm = BITMAP::default();
        GetObjectW(b.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _));
        let mut bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: bm.bmWidth, biHeight: -bm.bmHeight, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        img = Image { w: bm.bmWidth, h: bm.bmHeight, px: vec![0; bm.bmWidth as usize * bm.bmHeight as usize * 4] };
        let dc = GetDC(None);
        GetDIBits(dc, b, 0, img.h as u32, Some(img.px.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        _ = DeleteObject(b.into());
    }
    (img, sec)
} }
/// Hands the pictures now on screen to the loaders, replacing whatever scrolled out of view.
fn fetch_pictures() {
    let (s, want) = (s(), s().want.take());
    let mut pics = s.pics.borrow_mut();
    if pics.len() > 240 { let mut extra = pics.len() - 140; pics.retain(|_, p| { let drop = extra > 0 && p.used + 1 < s.frame.get(); extra -= drop as usize; !drop }) }
    let mut loader = s.loader.borrow_mut();
    if loader.is_none() {
        if want.is_empty() { return }
        let l = Arc::new(Loader { m: Mutex::default(), cv: Condvar::new(), size: 256.max(px(230.)) });
        for _ in 0..2 { let l = l.clone(); std::thread::spawn(move || {
            let _com = Com::sta();
            unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            loop {
                let (key, path) = {
                    let mut q = l.cv.wait_while(lock(&l.m), |q| !q.stop && q.q.is_empty()).unwrap_or_else(|e| e.into_inner());
                    if q.stop { break }
                    let Some(job) = q.q.pop_front() else { continue };
                    q.busy.insert(job.0.clone());
                    job
                };
                let (img, sec) = load_picture(&path, l.size);
                post_box(main_window(), WM_APP_PICTURE, 0, Box::new(Picture { from: l.clone(), key, img, sec }));
            }
        }); }
        *loader = Some(l);
    }
    if let Some(l) = &*loader { { let mut q = lock(&l.m); q.q = want.into_iter().filter(|w| !q.busy.contains(&w.0)).collect() } l.cv.notify_all() }
}
pub fn on_picture(m: Box<Picture>) {
    let s = s();
    lock(&m.from.m).busy.remove(&m.key);
    if s.h.get().is_invalid() || !s.loader.borrow().as_ref().is_some_and(|l| Arc::ptr_eq(l, &m.from)) { return }
    s.pics.borrow_mut().insert(m.key, Pic { img: m.img, bmp: None, sec: m.sec, used: s.frame.get() });
    refresh();
}

// ---- window ------------------------------------------------------------------
/// A game in Fullscreen is minimised when the overlay opens. One that takes the screen straight back is minimised again.
fn keep_visible() { unsafe {
    let s = s();
    if !s.owned.get() || s.closing.get() || app::testing() { return }
    let (f, t, h) = (GetForegroundWindow(), now(), s.h.get());
    if (f == s.prev.get() || screen_taken(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST))) && !IsIconic(s.prev.get()).as_bool() && s.tries.get() < 3 && t > s.next_try.get() {
        log!("overlay: the game holds on to the screen, minimising it");
        _ = ShowWindowAsync(s.prev.get(), SW_MINIMIZE);
        s.tries.set(s.tries.get() + 1); s.next_try.set(t + 5_000_000); s.settle.set(t + 10_000_000);
    }
    if f != h && t < s.settle.get() { _ = SetForegroundWindow(h); }
} }
fn close() { leave(false) }
/// `back`: to the game that was minimised for the overlay. It stays minimised otherwise.
fn leave(back: bool) { unsafe {
    let s = s();
    if !is_open() { return }
    end_rename(true); end_find(); preview::end_rename(true); preview::close(""); end_hotkey(None);
    s.closing.set(true); s.t0.set(now());
    let (f, h, prev) = (GetForegroundWindow(), s.h.get(), s.prev.get());
    if (f == h || (s.tries.get() > 0 && (f.is_invalid() || f == prev))) && IsWindow(Some(prev)).as_bool() { // hand focus back to the game
        let away = s.full.get() || IsIconic(prev).as_bool(); // some games in Fullscreen minimise themselves
        if away && back { _ = ShowWindowAsync(prev, SW_RESTORE); }
        if !away || back { _ = SetForegroundWindow(prev); }
    }
    if settings().animations { SetTimer(Some(h), 1, 10, None); } else { _ = ShowWindow(h, SW_HIDE); post(h, WM_TIMER, 1, 0); } // posted: we may be inside one of its messages
} }
/// The viewer's name box lost the focus to another program.
pub fn lost_focus() { let s = s(); if !s.h.get().is_invalid() && !s.modal.get() && !app::testing() { post(s.h.get(), WM_CLOSE, 0, 0); } }
fn scroll_to(v: f32) { let s = s(); s.scroll.set(v.min(s.content.get() - (s.height.get() - s.top.get())).max(0.)); refresh() }

fn timer(h: HWND, id: usize) {
    let s = s();
    if id == 1 {
        let k = if settings().animations { ((now() - s.t0.get()) as f32 / 1.5e6).min(1.) } else { 1. };
        let e = 1. - (1. - k).powi(3);
        s.anim.set(if s.closing.get() { 1. - e } else { e });
        if s.closing.get() && k >= 1. { unsafe { _ = DestroyWindow(h) } return }
        if k >= 1. { unsafe { _ = KillTimer(Some(h), 1) } }
        let m = s.mon.get();
        unsafe { _ = SetWindowPos(h, Some(HWND_TOPMOST), m.left, m.top, ((WIDTH * s.scale.get() * s.anim.get()) as i32).max(1), m.bottom - m.top, SWP_NOACTIVATE) };
        return render();
    }
    keep_visible();
    if app::copied_over() { refresh(); preview::refresh() }
    if s.open.get() == "Audio" && settings().mic_on { AUDIO.meter_until.store(now() + 5_000_000, Relaxed); if !AUDIO.running() { AUDIO.start(false) } refresh() } // level meter
    let t = if REC.active() { (now() - REC.started_at()) / HNS } else { -1 };
    if s.shown_sec.replace(t) != t { refresh() }
}
/// What a key does while a shortcut is being chosen: nothing yet, cancel it (`Some(None)`), or set it, to 0 for none.
pub fn new_shortcut(k: VIRTUAL_KEY) -> Option<Option<u32>> {
    if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN].contains(&k) { return None }
    let m = app::modifiers(|v| unsafe { GetKeyState(v.0 as i32) } < 0);
    if k == VK_ESCAPE { return Some(None) }
    if k == VK_BACK && m == 0 { return Some(Some(0)) }
    if m == 0 && !(VK_F1.0..=VK_F24.0).contains(&k.0) { return None } // a bare letter would swallow typing everywhere
    Some(Some(m << 16 | k.0 as u32))
}
fn key_down(k: VIRTUAL_KEY) {
    let s = s();
    if s.hk_row.get() != 0 {
        if let Some(v) = new_shortcut(k) { end_hotkey(v) }
        return;
    }
    let editing = s.edit.get() != 0;
    if k == VK_ESCAPE {
        if editing { s.edit.set(0); return refresh() }
        if !s.confirm.take().is_empty() { refresh() } else if preview::key(k) {} else if s.view.get() != View::Main { go(back()) } else { leave(true) }
        return;
    }
    if editing || preview::key(k) { return }
    let v = s.height.get() - s.top.get();
    match k { VK_PRIOR => scroll_to(s.scroll.get() - v * 0.9), VK_NEXT => scroll_to(s.scroll.get() + v * 0.9), VK_HOME => scroll_to(0.), VK_END => scroll_to(s.content.get()), _ => {} }
}
fn clipboard_text() -> String { unsafe {
    if OpenClipboard(Some(s().h.get())).is_err() { return String::new() }
    let r = GetClipboardData(13 /* CF_UNICODETEXT */).ok().and_then(|h| { let g = HGLOBAL(h.0 as _); let p = GlobalLock(g) as *const u16; (!p.is_null()).then(|| { let t = text(std::slice::from_raw_parts(p, (GlobalSize(g) / 2).min(100))); _ = GlobalUnlock(g); t }) });
    _ = CloseClipboard();
    r.unwrap_or_default()
} }
fn typed(c: u32) {
    let s = s();
    if s.edit.get() == 0 { return }
    let (mut t, hex) = (s.edit_text.borrow_mut(), s.edit.get() == COLOR_CODE);
    match char::from_u32(c) { Some('\r') => s.edit_done.set(true), Some('\u{16}') if hex => { *t = clipboard_text().trim().trim_start_matches('#').chars().filter(char::is_ascii_hexdigit).take(6).collect() }
        Some(c) if t.len() < 6 && (c.is_ascii_digit() || if hex { c.is_ascii_hexdigit() } else { c == ':' }) => t.push(c.to_ascii_uppercase()), Some('\u{8}') => { t.pop(); } _ => {} }
    refresh();
}
fn cleanup() {
    let s = s();
    s.name_box.take(); s.find_box.take(); s.query.take(); s.found.take(); s.rename.take(); s.confirm.take();
    let f = s.font.take();
    if !f.is_invalid() { unsafe { _ = DeleteObject(f.into()) } }
    TURN.fetch_add(1, SeqCst);
    s.h.take(); s.closing.set(false); s.canvas.take(); s.recents.take(); s.loaded.set(false);
    if let Some(l) = s.loader.take() { lock(&l.m).stop = true; l.cv.notify_all() }
    s.pics.take(); s.want.take(); s.show.take(); s.rows.take(); s.skip.take(); s.game.take(); s.after.take();
    s.view.set(View::Main); for v in &s.saved { v.set(0.) }
    preview::cool();
    s.kind.set(0); s.content.set(0.); s.cover.set((0., 0.)); s.drag.set(Drag::No); s.edit.set(0); s.edit_done.set(false); s.drop.set(""); s.m.reset();
    set_accent(settings().accent); // closed in the middle of a drag
    if AUDIO.running() && !AUDIO.recording() { AUDIO.stop() }
}
unsafe extern "system" fn proc(h: HWND, u: u32, a: WPARAM, l: LPARAM) -> LRESULT { unsafe {
    let s = s();
    let sent = HWND(l.0 as _);
    match u {
        WM_PAINT => { _ = ValidateRect(Some(h), None); render() }
        WM_APP_REFRESH => if sent == s.name_box.get() { end_rename(true) }, // the name box lost focus
        WM_COMMAND => if !sent.is_invalid() && sent == s.find_box.get() && high(a.0) == EN_CHANGE { *s.query.borrow_mut() = window_text(sent); s.scroll.set(0.); find(); refresh() },
        WM_CTLCOLOREDIT => return color_box(a),
        WM_ERASEBKGND => return LRESULT(1),
        WM_TIMER => timer(h, a.0),
        WM_MOUSEMOVE => { track_leave(h); s.m.at(l, s.scale.get()); refresh() }
        WM_MOUSELEAVE => if !s.m.down.get() && !app::testing() { s.m.away(); refresh() },
        WM_LBUTTONDOWN => {
            preview::end_rename(true);
            if !s.name_box.get().is_invalid() { focus(h) }
            s.m.at(l, s.scale.get()); s.m.down.set(true); s.m.pressed.set(true); SetCapture(h);
            end_hotkey(None);
            if s.edit.get() != 0 { s.edit_done.set(true); render(); s.m.pressed.set(true) }
            render(); refresh();
        }
        WM_LBUTTONUP => { s.m.down.set(false); s.m.released.set(true); _ = ReleaseCapture(); render(); refresh() }
        WM_MOUSEWHEEL => { end_rename(true); scroll_to(s.scroll.get() - (a.0 >> 16) as i16 as f32 * if s.view.get() == View::Gallery { 1.2 } else { 0.7 }) }
        WM_SETCURSOR => { set_cursor(s.m.hand.get()); return LRESULT(1) }
        WM_KEYDOWN | WM_SYSKEYDOWN => key_down(VIRTUAL_KEY(a.0 as u16)),
        WM_XBUTTONUP => { if high(a.0) == XBUTTON1 as u32 && s.view.get() != View::Main { go(back()) } return LRESULT(1) }
        WM_CHAR => typed(a.0 as u32),
        WM_ACTIVATE => {
            let mut o = sent; // our own viewer doesn't count
            while !o.is_invalid() && o != h { o = GetWindow(o, GW_OWNER).unwrap_or_default() }
            if low(a.0) == WA_INACTIVE && !s.modal.get() && !app::testing() && o.is_invalid() && !(s.owned.get() && now() < s.settle.get() && GetAsyncKeyState(VK_LBUTTON.0 as i32) >= 0) { close() } // the game may still be moving: only a click counts
        }
        WM_CLOSE => close(),
        WM_DESTROY => cleanup(),
        _ => return DefWindowProcW(h, u, a, l),
    }
    LRESULT(0)
} }
/// For `update::REOPEN`.
pub fn to_reopen() -> isize { let s = s(); if !is_open() { -1 } else if s.full.get() && unsafe { IsIconic(s.prev.get()) }.as_bool() { s.prev.get().0 as isize } else { 0 } }
/// Opens or closes the overlay.
pub fn toggle() { unsafe {
    let s = s();
    if is_open() { return close() }
    if !s.h.get().is_invalid() { _ = DestroyWindow(s.h.get()) }
    register(SIDEBAR, proc);
    s.prev.set(GetForegroundWindow());
    update_target();
    let (m, mut r) = overlay_monitor();
    s.full.set(!app::testing() && !s.prev.get().is_invalid() && window_pid(s.prev.get()) != GetCurrentProcessId() && game_fullscreen());
    let game = HWND(update::REOPEN.swap(-1, Relaxed) as _); // before an update
    if (game.0 as isize) > 0 && IsIconic(game).as_bool() { s.prev.set(game); s.full.set(true) }
    let taken = target().game && target().hwnd == s.prev.get() && screen_taken(m); // never minimise another program for it
    if s.full.get() {
        log!("overlay: minimising {}", target().name);
        _ = ShowWindowAsync(s.prev.get(), SW_MINIMIZE);
        for _ in 0..60 { if IsIconic(s.prev.get()).as_bool() && GetForegroundWindow() != s.prev.get() { break } sleep(10) }
        let n = monitor_info(m).rcMonitor; // the screen is back to its own resolution
        if n != RECT::default() { r = n }
    }
    let (slide, t) = (settings().animations, now());
    s.mon.set(r); s.scale.set(scale_of(m)); s.height.set((r.bottom - r.top) as f32 / s.scale.get()); s.scroll.set(0.); s.anim.set(if slide { 0. } else { 1. }); s.t0.set(t);
    s.owned.set(taken || s.full.get()); s.tries.set(0); s.next_try.set(t + 2_000_000); s.settle.set(t + 15_000_000); s.shown_sec.set(-1);
    *s.mics.borrow_mut() = list_devices(true); *s.speakers.borrow_mut() = list_devices(false);
    let Ok(h) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, SIDEBAR, w!("simple clips"), WS_POPUP | WS_CLIPCHILDREN, r.left, r.top, if slide { 1 } else { px(WIDTH) }, r.bottom - r.top, None, None, Some(hinstance()), None) else { return };
    s.h.set(h);
    hide_from_capture(h);
    render(); // the first drawing is slow: do it before showing, and start the slide after
    s.t0.set(now());
    _ = ClipCursor(None);
    if app::testing() { _ = ShowWindow(h, SW_SHOWNA); } else { _ = ShowWindow(h, SW_SHOW); _ = SetForegroundWindow(h); focus(h) }
    // Games hide the pointer while you aim, and it would stay hidden until it is over the overlay.
    let mut c = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    if !app::testing() && GetCursorInfo(&mut c).is_ok() && c.flags != CURSOR_SHOWING { _ = SetCursorPos(r.left + px(WIDTH / 2.), (r.top + r.bottom) / 2); }
    if slide { SetTimer(Some(h), 1, 10, None); }
    SetTimer(Some(h), 2, 40, None);
    recents_changed();
    update::check(false);
    preview::prewarm();
} }
