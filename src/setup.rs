//! The installer and the uninstaller. The setup file is the program itself with a mark at the end, so there is one thing to
//! build and download, and it draws with the same parts as the overlay. Everything goes in the user's own folders and
//! registry: no admin rights.
use crate::common::*;
use crate::gfx::*;
use crate::settings::{Settings, defaults};
use crate::sidebar::{hotkey_text, new_shortcut};
use crate::{app, log, update};
use std::cell::{Cell, RefCell};
use std::sync::Mutex;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const EXE: &str = "simple clips.exe";
const MARK: &[u8] = b"\0simple clips setup";
/// Whether this file is the one to download, not the installed program.
pub fn is_setup() -> bool { use std::io::*; let mut b = vec![0; MARK.len()]; std::fs::File::open(exe_path()).and_then(|mut f| { f.seek(SeekFrom::End(-(MARK.len() as i64)))?; f.read_exact(&mut b) }).is_ok() && b == MARK }
/// The program in a setup file.
pub fn unpack(mut b: Vec<u8>) -> Option<Vec<u8>> { if !b.starts_with(b"MZ") || !b.ends_with(MARK) { return None } b.truncate(b.len() - MARK.len()); Some(b) }

/// What to do, from the command line and then the window.
#[derive(Clone, Default)]
pub struct Plan { pub remove: bool, pub quiet: bool, /** What Windows lists it as; tests use their own */ pub name: String, pub dir: String, start: bool, desktop: bool, /** Delete the settings too */ wipe: bool }
#[derive(Clone, PartialEq)]
enum Step { Ready, Busy, Done, Failed(String) }
static STEP: Mutex<Step> = Mutex::new(Step::Ready);

// ---- registry and shortcuts --------------------------------------------------
fn entry(name: &str) -> HSTRING { w(&format!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{name}")) }
fn read_text(key: &HSTRING, name: &str) -> String {
    let mut b = [0u16; 1200];
    let mut n = size_of_val(&b) as u32;
    if unsafe { RegGetValueW(HKEY_CURRENT_USER, key, &w(name), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as _), Some(&mut n)) }.is_ok() { text(&b) } else { String::new() }
}
fn write_text(key: &HSTRING, name: &str, v: &str) -> bool { let v = w(v); unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key, &w(name), REG_SZ.0, Some(v.as_ptr() as _), (v.len() as u32 + 1) * 2) }.is_ok() }
fn write_number(key: &HSTRING, name: &str, v: u32) { unsafe { _ = RegSetKeyValueW(HKEY_CURRENT_USER, key, &w(name), REG_DWORD.0, Some(&v as *const _ as _), 4) } }
fn same_path(a: &str, b: &str) -> bool { !a.is_empty() && a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\')) }
/// After an update: Windows' list shows the new version, if it was this copy that was installed.
pub fn note_version(v: &str) { let k = entry("simple clips"); if same_path(&read_text(&k, "InstallLocation"), app_dir()) { write_text(&k, "DisplayVersion", v); } }

fn known(id: &GUID) -> String { unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }.map(take_text).unwrap_or_default() }
fn menu_link(name: &str) -> String { format!("{}\\{name}.lnk", known(&FOLDERID_Programs)) }
fn desktop_link(name: &str) -> String { format!("{}\\{name}.lnk", known(&FOLDERID_Desktop)) }
fn link(at: &str, exe: &str) -> Result<()> { unsafe {
    let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_ALL)?;
    l.SetPath(&w(exe))?; l.SetWorkingDirectory(&w(dir_of(exe)))?; l.SetDescription(w!("Instant replay, recording and screenshots"))?;
    l.cast::<IPersistFile>()?.Save(&w(at), true)
} }

// ---- the work ----------------------------------------------------------------
fn window_class(p: &Plan) -> PCWSTR { if p.name == "simple clips" { w!("simpleclips.main") } else { w!("simpleclips.main.own") } }
fn running(p: &Plan) -> Option<HWND> { unsafe { FindWindowW(window_class(p), None) }.ok() }
/// The program of a process.
fn image_of(pid: u32) -> String { unsafe {
    let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
    let (mut b, mut n) = ([0u16; 1024], 1024);
    _ = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n);
    _ = CloseHandle(h);
    text(&b)
} }
/// Waits until a process is gone. True if it is.
pub fn wait_for(pid: u32, ms: u32) -> bool { unsafe { let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else { return true }; let r = WaitForSingleObject(h, ms); _ = CloseHandle(h); r == WAIT_OBJECT_0 } }
/// It finishes a clip or recording first, so this can take a moment.
fn quit_running(p: &Plan) -> std::result::Result<(), String> {
    let Some(h) = running(p) else { return Ok(()) };
    let pid = window_pid(h);
    post(h, WM_APP_CMD, app::Cmd::Quit as usize, 0);
    if wait_for(pid, 60_000) { Ok(()) } else { Err("simple clips is still running. Quit it and try again.".into()) }
}
/// Another copy whose settings are worth keeping: the running one, or the one that starts with Windows.
fn earlier(p: &Plan) -> Option<String> {
    let from = running(p).map(|h| image_of(window_pid(h))).filter(|e| !e.is_empty()).unwrap_or_else(|| app::autostart_entry(&p.name).split('"').nth(1).unwrap_or("").into());
    let d = dir_of(&from);
    (!d.is_empty() && !same_path(d, &p.dir) && attributes(&format!("{d}\\settings.ini")).is_some() && attributes(&format!("{}\\settings.ini", p.dir)).is_none()).then(|| d.to_string())
}
fn install(p: &Plan) -> std::result::Result<(), String> {
    let exe = format!("{}\\{EXE}", p.dir);
    let bytes = std::fs::read(exe_path()).ok().and_then(unpack).ok_or("This setup file is damaged. Download it again.")?;
    let no = |_| format!("Can't write to {}. Choose another folder.", p.dir);
    if !ensure_dir(&p.dir) { return Err(no(())) }
    let fresh = format!("{}\\simple clips.new.exe", p.dir);
    std::fs::write(&fresh, &bytes).map_err(|_| no(()))?;
    let keep = earlier(p);
    let ini = format!("{}\\settings.ini", p.dir);
    if keep.is_none() && attributes(&exe).is_some() { Settings::settle(&ini, &exe); }
    let swapped = quit_running(p).and_then(|_| {
        for _ in 0..50 { if unsafe { MoveFileExW(&w(&fresh), &w(&exe), MOVEFILE_REPLACE_EXISTING) }.is_ok() { return Ok(()) } sleep(100) } // a virus scanner may be reading it
        Err(format!("Can't replace {exe}"))
    });
    if swapped.is_err() { _ = delete_file(&fresh); return swapped }
    if let Some(d) = keep { _ = std::fs::copy(format!("{d}\\settings.ini"), &ini); }
    _ = std::fs::write(format!("{}\\licenses.txt", p.dir), concat!("simple clips uses RNNoise for noise suppression:\r\n\r\n", include_str!("../third_party/rnnoise/COPYING")));
    let bad = |e: Error| format!("Installed, but the shortcut couldn't be made ({})", Hr(&e));
    link(&menu_link(&p.name), &exe).map_err(bad)?;
    if p.desktop { link(&desktop_link(&p.name), &exe).map_err(bad)? } else { _ = delete_file(&desktop_link(&p.name)) }
    app::set_autostart_entry(&p.name, p.start.then_some(&exe));
    let (k, t) = (entry(&p.name), unsafe { GetLocalTime() });
    let as_name = if p.name == "simple clips" { String::new() } else { format!(" --name \"{}\"", p.name) };
    let ok = write_text(&k, "DisplayName", &p.name);
    for (n, v) in [("DisplayVersion", update::VERSION), ("DisplayIcon", &format!("{exe},0")), ("Publisher", update::owner()), ("InstallLocation", &p.dir), ("InstallDate", &format!("{:04}{:02}{:02}", t.wYear, t.wMonth, t.wDay)),
        ("UninstallString", &format!("\"{exe}\" --uninstall{as_name}")), ("QuietUninstallString", &format!("\"{exe}\" --uninstall --quiet{as_name}")), ("URLInfoAbout", update::REPO)] { if !v.is_empty() { write_text(&k, n, v); } }
    write_number(&k, "EstimatedSize", (bytes.len() / 1024) as u32); write_number(&k, "NoModify", 1); write_number(&k, "NoRepair", 1);
    if ok { Ok(()) } else { Err("Installed, but Windows didn't add it to its list of apps.".into()) }
}
/// Removes what `install` made and what the program writes next to itself, and nothing else that may be in the folder.
fn uninstall(p: &Plan) -> std::result::Result<(), String> {
    quit_running(p)?;
    let exe = format!("{}\\{EXE}", p.dir);
    for i in 0.. {
        if attributes(&exe).is_none() || delete_file(&exe).is_ok() { break }
        if i == 50 { return Err(format!("Can't delete {exe}")) }
        sleep(100);
    }
    for f in ["simple clips.old.exe", "simple clips.new.exe", "simple clips.log", "simple clips.log.old", "licenses.txt"] { _ = delete_file(&format!("{}\\{f}", p.dir)); }
    if p.wipe { _ = delete_file(&format!("{}\\settings.ini", p.dir)); }
    unsafe { _ = RemoveDirectoryW(&w(&p.dir)) }; // only goes if it is empty
    for l in [menu_link(&p.name), desktop_link(&p.name)] { _ = delete_file(&l); }
    if app::autostart_entry(&p.name).to_lowercase().contains(&exe.to_lowercase()) { app::set_autostart_entry(&p.name, None) } // another copy may have it
    unsafe { _ = RegDeleteTreeW(HKEY_CURRENT_USER, &entry(&p.name)) };
    Ok(())
}
fn work(p: &Plan) -> std::result::Result<(), String> { if p.remove { uninstall(p) } else { install(p) } }

// ---- the window --------------------------------------------------------------
const W: f32 = 460.;
const H: f32 = 480.;
const L: f32 = 30.;
const R: f32 = W - L;
#[derive(Default)]
struct State { h: Cell<HWND>, m: Mouse, scale: Cell<f32>, rt: RefCell<Option<ID2D1HwndRenderTarget>>, plan: RefCell<Plan>, after: RefCell<Option<Job>>, /** Installed before */ again: Cell<bool>, /** The shortcut being chosen, from 1, and the keys pressed for it */ taking: Cell<usize>, taken: Cell<Option<(usize, u32)>>, note: RefCell<String> }
keep!(s: State = { let s = State::default(); s.m.away(); s });
fn after(f: impl FnOnce() + 'static) { *s().after.borrow_mut() = Some(Box::new(f)) }
fn step() -> Step { lock(&STEP).clone() }

fn go() {
    if step() == Step::Busy { return }
    *lock(&STEP) = Step::Busy;
    redraw(s().h.get());
    let (p, h) = (s().plan.borrow().clone(), s().h.get().0 as isize);
    std::thread::spawn(move || {
        let _com = Com::sta();
        let r = work(&p);
        *lock(&STEP) = match r { Ok(()) => Step::Done, Err(e) => Step::Failed(e) };
        redraw(HWND(h as _));
    });
}
fn main_button() {
    match step() {
        Step::Busy => {}
        Step::Done => { if !s().plan.borrow().remove { start(&format!("{}\\{EXE}", s().plan.borrow().dir), "--overlay"); } unsafe { _ = DestroyWindow(s().h.get()) } }
        _ => go(),
    }
}
/// Starts a program of ours.
pub fn start(exe: &str, args: &str) -> bool { unsafe {
    let (mut line, si, mut pi) = (wide(&format!("\"{exe}\" {args}\0")), STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() }, PROCESS_INFORMATION::default());
    let ok = CreateProcessW(&w(exe), Some(PWSTR(line.as_mut_ptr())), None, None, false, PROCESS_CREATION_FLAGS(0), None, &w(dir_of(exe)), &si, &mut pi).is_ok();
    if ok { _ = AllowSetForegroundWindow(pi.dwProcessId); _ = CloseHandle(pi.hProcess); _ = CloseHandle(pi.hThread); }
    ok
} }
fn choose_folder() {
    let r = (|| unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)?;
        d.SetOptions(d.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        if let Ok(i) = SHCreateItemFromParsingName::<_, _, IShellItem>(&w(dir_of(&s().plan.borrow().dir)), None) { _ = d.SetFolder(&i) }
        d.Show(Some(s().h.get()))?;
        Ok::<_, Error>(take_text(d.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?))
    })();
    let Ok(mut d) = r else { return };
    while d.ends_with('\\') { d.pop(); }
    // A folder of its own, unless that is what was picked.
    if !file_of(&d).eq_ignore_ascii_case("simple clips") && attributes(&format!("{d}\\{EXE}")).is_none() { d += "\\simple clips" }
    s().plan.borrow_mut().dir = d;
    look();
}
/// What to tell before installing.
fn look() {
    let p = s().plan.borrow();
    *s().note.borrow_mut() = match (running(&p).is_some(), earlier(&p).is_some() && !p.remove) {
        (true, true) => "The simple clips that is running will close. Its settings are kept.", (true, _) => "simple clips is running and will close first.",
        (_, true) => "Keeps the settings of the simple clips you already have.", _ if p.remove => "", _ => "Just for you. No admin rights needed.",
    }.into();
}

struct Ui { p: Paint, s: &'static State }
impl Ui {
    fn hit(&self, r: Rect) -> bool { self.s.m.over(&r) }
    fn button(&self, id: i32, t: &str, r: Rect, c: (u32, u32, u32), on: bool) -> bool {
        self.p.round(r, if !on { 0x2c2c2c } else if self.hit(r) { c.1 } else { c.0 }, 3.);
        self.p.text(t, r, if on { c.2 } else { 0x7a7a7a }, 14.5, Style { align: 1, ..BOLD });
        on && self.s.m.click(id, self.hit(r))
    }
    fn toggle(&self, id: i32, y: f32, t: &str, on: bool) -> bool {
        self.p.text(t, rc(L, y, R - 60., y + 26.), 0xeeeeee, 15., PLAIN);
        let (x, y1) = (R - 38., y + 13.);
        self.p.round(rc(x, y1 - 7., x + 34., y1 + 7.), if on { accent_dim() } else { 0x4a4a4a }, 7.); self.p.dot(if on { x + 29. } else { x + 5. }, y1, 10., if on { accent() } else { 0xa8a8a8 }, 1.);
        self.s.m.click(id, self.hit(rc(L, y - 4., R, y + 30.)))
    }
    fn frame(&self) {
        let (p, step, plan) = (&self.p, step(), self.s.plan.borrow().clone());
        let (busy, failed) = (step == Step::Busy, matches!(step, Step::Failed(_)));
        self.s.m.hand.set(false);
        p.clear(0x1a1a1a, 1.);
        p.outline(rc(0., 0., W, H), 0x3a3a3a, 0., 1., 1.);
        let x = rc(W - 44., 8., W - 8., 44.);
        let c = if self.hit(x) { 0xffffff } else { 0xa0a0a0 };
        if !busy { p.line(W - 31., 21., W - 21., 31., c, 1.6); p.line(W - 21., 21., W - 31., 31., c, 1.6); if self.s.m.click(1, self.hit(x)) { after(|| unsafe { _ = DestroyWindow(s().h.get()) }) } }
        p.replay_icon(W / 2., 82., 38., accent());
        let mid = |t: &str, y: f32, h: f32, c, size, bold| p.text(t, rc(L, y, R, y + h), c, size, Style { align: 1, bold, ..PLAIN });
        mid("simple clips", 134., 34., 0xffffff, 25., true);
        let set = |f: &mut dyn FnMut(&mut Plan)| f(&mut self.s.plan.borrow_mut());
        let bright = (accent(), accent_hot(), on_accent());
        let (main, under) = (rc(L, 382., R, 424.), rc(L, 434., R, 466.));
        if step == Step::Done {
            if plan.remove { mid("Uninstalled", 168., 22., 0x979797, 13.5, false); mid("Your clips, recordings and screenshots are still in your gallery.", 262., 24., 0xcfcfcf, 14., false) } else {
                mid(&format!("Version {} is installed", update::VERSION), 168., 22., 0x979797, 13.5, false);
                let (ini, d) = (format!("{}\\settings.ini", plan.dir), defaults());
                let mut set = Settings::load(&ini);
                let mut changed = false;
                for (i, (t, k, usual)) in [("Open the overlay", &mut set.hk_sidebar, d.hk_sidebar), ("Save a clip", &mut set.hk_save, d.hk_save), ("Record", &mut set.hk_record, d.hk_record), ("Screenshot", &mut set.hk_shot, d.hk_shot)].into_iter().enumerate() {
                    let y = 218. + i as f32 * 36.;
                    p.text(t, rc(L, y, 240., y + 28.), 0xeeeeee, 15., PLAIN);
                    let b = rc(R - 150., y, R, y + 28.);
                    let taking = self.s.taking.get() == i + 1;
                    p.round(b, if taking { accent_over(0x181818, 0.15) } else if self.hit(b) { 0x3a3a3a } else { 0x2c2c2c }, 3.);
                    p.text(&if taking { "Press a shortcut…".into() } else { hotkey_text(*k) }, b, if taking || *k != 0 { accent() } else { 0x8c8c8c }, 13.5, CENTER);
                    if self.s.m.click(20 + i as i32, self.hit(b)) { self.s.taking.set(i + 1); redraw(self.s.h.get()) }
                    if let Some((row, v)) = self.s.taken.get() && row == i + 1 { self.s.taken.set(None); if *k != v && (v != 0 || i > 0) { *k = v; changed = true } } // the overlay's can't be cleared
                    let c = rc(b.left - 32., y, b.left - 4., y + 28.);
                    if *k != usual || i > 0 { // not the one for the overlay: everything else can be set there
                        p.key_button(c, *k, usual, self.hit(c));
                        if self.s.m.click(10 + i as i32, self.hit(c)) { *k = if *k == usual { 0 } else { usual }; changed = true }
                    }
                }
                if changed { if !set.save(&ini) { log!("setup: can't write {ini}") } redraw(self.s.h.get()) }
                p.text("Click a shortcut to change it. Backspace clears it.", under, 0x8a8a8a, 12.5, Style { align: 1, ..WRAP });
            }
            if self.button(2, if plan.remove { "Close" } else { "Open simple clips" }, main, if plan.remove { (0x343434, 0x454545, 0xeaeaea) } else { bright }, true) { after(main_button) }
            return;
        }
        let again = self.s.again.get();
        mid(&if plan.remove { "Uninstall".into() } else { format!("Version {}", update::VERSION) }, 168., 22., 0x979797, 13.5, false);
        if plan.remove {
            p.text("Removes the program and its shortcuts from this PC. Your clips, recordings and screenshots stay where they are.", rc(L, 222., R, 262.), 0xcfcfcf, 14., WRAP);
            if self.toggle(4, 286., "Delete my settings too", plan.wipe) && !busy { set(&mut |p| p.wipe = !p.wipe) }
        } else {
            p.text("Location", rc(L, 212., 200., 236.), 0xeeeeee, 15., PLAIN);
            p.text(&plan.dir, rc(L, 235., R - 100., 255.), 0x979797, 13., PLAIN);
            if self.button(3, "Change", rc(R - 84., 217., R, 249.), (0x343434, 0x454545, 0xeaeaea), !busy) { after(choose_folder) }
            p.rect(rc(L, 270., R, 271.), 0x343434);
            if self.toggle(4, 286., "Start with Windows", plan.start) && !busy { set(&mut |p| p.start = !p.start) }
            if self.toggle(5, 326., "Desktop shortcut", plan.desktop) && !busy { set(&mut |p| p.desktop = !p.desktop) }
        }
        let t = match (plan.remove, busy) { (true, true) => "Uninstalling…", (true, _) => "Uninstall", (_, true) => "Installing…", _ if failed => "Try again", _ if again => "Install again", _ => "Install" };
        if self.button(2, t, main, if plan.remove { (0x8f2a23, RED, 0xffffff) } else { bright }, !busy) { after(main_button) }
        if let Step::Failed(e) = &step { p.text(e, under, RED, 12.5, Style { align: 1, ..WRAP }) } else { p.text(&self.s.note.borrow(), under, 0x8a8a8a, 12.5, Style { align: 1, ..WRAP }) }
    }
}
fn render(h: HWND) { unsafe {
    let s = s();
    if s.rt.borrow().is_none() {
        let mut r = RECT::default();
        _ = GetClientRect(h, &mut r);
        let at = D2D1_HWND_RENDER_TARGET_PROPERTIES { hwnd: h, pixelSize: D2D_SIZE_U { width: r.right as u32, height: r.bottom as u32 }, presentOptions: D2D1_PRESENT_OPTIONS_NONE };
        match d2d().CreateHwndRenderTarget(&target_properties(D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ALPHA_MODE_IGNORE, s.scale.get()), &at) { Ok(t) => *s.rt.borrow_mut() = Some(t), Err(e) => return log!("setup: can't draw {}", Hr(&e)) }
    }
    let ok = s.rt.borrow().as_ref().is_some_and(|t| (|| { let p = Paint::new(&t.cast()?)?; t.BeginDraw(); Ui { p, s }.frame(); t.EndDraw(None, None) })().is_ok());
    if !ok { s.rt.take(); redraw(h) }
    s.m.drawn();
    let f = s.after.take();
    if let Some(f) = f { f(); redraw(h) }
} }
unsafe extern "system" fn proc(h: HWND, u: u32, a: WPARAM, l: LPARAM) -> LRESULT { unsafe {
    let s = s();
    match u {
        WM_PAINT => { _ = ValidateRect(Some(h), None); render(h) }
        WM_ERASEBKGND => return LRESULT(1),
        WM_NCHITTEST => { // the top moves the window
            let ((x, y), r) = (mouse_at(l), window_rect(h));
            let (x, y) = ((x - r.left) as f32 / s.scale.get(), (y - r.top) as f32 / s.scale.get());
            return LRESULT(if y < 190. && !(y < 48. && x > W - 48.) { HTCAPTION } else { HTCLIENT } as isize)
        }
        WM_MOUSEMOVE => { track_leave(h); s.m.at(l, s.scale.get()); redraw(h) }
        WM_MOUSELEAVE => if !s.m.down.get() { s.m.away(); redraw(h) },
        WM_LBUTTONDOWN => { s.taking.set(0); s.m.at(l, s.scale.get()); s.m.down.set(true); s.m.pressed.set(true); SetCapture(h); render(h); redraw(h) }
        WM_LBUTTONUP => { s.m.down.set(false); s.m.released.set(true); _ = ReleaseCapture(); render(h); redraw(h) }
        WM_SETCURSOR if low(l.0 as usize) == HTCLIENT => { set_cursor(s.m.hand.get()); return LRESULT(1) }
        WM_KEYDOWN | WM_SYSKEYDOWN if s.taking.get() != 0 => if let Some(v) = new_shortcut(VIRTUAL_KEY(a.0 as u16)) {
            let row = s.taking.take();
            if let Some(v) = v { s.taken.set(Some((row, v))) }
            redraw(h);
        },
        WM_SYSKEYUP | WM_SYSCHAR if step() == Step::Done => {} // or Alt would open the window's menu
        WM_ACTIVATE if low(a.0) == WA_INACTIVE && s.taking.take() != 0 => redraw(h),
        WM_KEYDOWN => match VIRTUAL_KEY(a.0 as u16) { VK_RETURN if !s.plan.borrow().remove || step() == Step::Done => { main_button(); redraw(h) } VK_ESCAPE => post(h, WM_CLOSE, 0, 0).then_some(()).unwrap_or_default(), _ => {} },
        WM_CLOSE => if step() != Step::Busy { _ = DestroyWindow(h) },
        WM_DESTROY => { s.rt.take(); PostQuitMessage(0) }
        _ => return DefWindowProcW(h, u, a, l),
    }
    LRESULT(0)
} }

/// Installs or uninstalls; ends when that is done or the window is closed. The exit code is 0 if it worked.
pub fn run(mut p: Plan) -> i32 { unsafe {
    if p.name.is_empty() { p.name = "simple clips".into() }
    if p.name.contains('\\') { return 1 } // it names a registry key and files
    if p.remove && p.dir.is_empty() { // a program can't delete itself: a copy does it
        let copy = format!("{}\\uninstall.exe", crate::settings::windows_temp());
        ensure_dir(dir_of(&copy));
        if std::fs::copy(exe_path(), &copy).is_err() { return 1 }
        return !start(&copy, &format!("--uninstall --dir \"{}\" --name \"{}\"{} --after {}", app_dir(), p.name, if p.quiet { " --quiet" } else { "" }, GetCurrentProcessId())) as i32;
    }
    let before = read_text(&entry(&p.name), "InstallLocation");
    s().again.set(!before.is_empty());
    if p.dir.is_empty() { p.dir = if before.is_empty() { format!("{}\\Programs\\{}", known(&FOLDERID_LocalAppData), p.name) } else { before.clone() } }
    p.start = before.is_empty() || !app::autostart_entry(&p.name).is_empty();
    p.desktop = attributes(&desktop_link(&p.name)).is_some();
    if p.quiet { return match work(&p) { Ok(()) => 0, Err(e) => { log!("setup: {e}"); 1 } } }

    let mut at = POINT::default();
    _ = GetCursorPos(&mut at);
    let m = MonitorFromPoint(at, MONITOR_DEFAULTTOPRIMARY);
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    _ = GetMonitorInfoW(m, &mut mi);
    let (k, r) = (scale_of(m), mi.rcWork);
    let (cw, ch) = ((W * k) as i32, (H * k) as i32);
    let icon = |n| LoadImageW(Some(hinstance()), PCWSTR(1 as _), IMAGE_ICON, GetSystemMetrics(n), GetSystemMetrics(n), LR_SHARED).map(|h| HICON(h.0)).unwrap_or_default();
    RegisterClassExW(&WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(proc), hInstance: hinstance(), lpszClassName: w!("simpleclips.setup"), hIcon: icon(SM_CXICON), hIconSm: icon(SM_CXSMICON), ..Default::default() });
    let title = if p.remove { "Uninstall simple clips" } else { "Install simple clips" };
    s().scale.set(k); *s().plan.borrow_mut() = p; look();
    let Ok(h) = CreateWindowExW(WS_EX_APPWINDOW, w!("simpleclips.setup"), &w(title), WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX, r.left + (r.right - r.left - cw) / 2, r.top + (r.bottom - r.top - ch) / 2, cw, ch, None, None, Some(hinstance()), None) else { return 1 };
    s().h.set(h);
    let round = DWMWCP_ROUND;
    _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
    if app::testing() { _ = SetWindowPos(h, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW); } else { _ = ShowWindow(h, SW_SHOW); _ = SetForegroundWindow(h); }
    let mut m = MSG::default();
    while GetMessageW(&mut m, None, 0, 0).0 > 0 { _ = TranslateMessage(&m); DispatchMessageW(&m); }
    (step() != Step::Done) as i32
} }
