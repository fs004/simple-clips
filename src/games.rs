//! Works out which game is running and what NVIDIA would call its folder.
//!
//! NVIDIA names folders after the driver profile that owns the exe ("Counter-strike 2", "Honkai: Star Rail"), with characters
//! Windows forbids turned into spaces. We ask the driver for the same profile, so both tools land in the same folder.
use crate::common::*;
use crate::log;
use crate::settings::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Read;
use std::sync::{LazyLock, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

/// A name with everything but letters and digits left out, for comparing.
pub fn key(s: &str) -> String { s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect() }
/// A name Windows accepts for a file or folder.
pub fn clean_name(s: &str) -> String {
    let r: String = s.chars().filter(|c| !matches!(c, '™' | '®' | '©')).map(|c| if c < ' ' || "<>:\"/\\|?*".contains(c) { ' ' } else { c }).collect();
    r.trim_end_matches([' ', '.']).trim_start_matches(' ').into()
}

/// The parts of NVIDIA's driver interface that look up a program's profile.
struct NvApi { create: Out, load: Handle, destroy: Handle, find: Find, info: Info }
type Out = extern "C" fn(*mut *mut c_void) -> i32;
type Handle = extern "C" fn(*mut c_void) -> i32;
type Find = extern "C" fn(*mut c_void, *mut u16, *mut *mut c_void, *mut App) -> i32;
type Info = extern "C" fn(*mut c_void, *mut c_void, *mut Prof) -> i32;
#[repr(C)]
struct App { ver: u32, predefined: u32, name: [u16; 2048], friendly: [u16; 2048], launcher: [u16; 2048], in_folder: [u16; 2048], flags: u32, cmd: [u16; 2048] }
#[repr(C)]
struct Prof { ver: u32, name: [u16; 2048], gpu: u32, predefined: u32, apps: u32, settings: u32 }
impl NvApi {
    fn open() -> Option<Self> { unsafe {
        let dll = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let q: extern "C" fn(u32) -> *const c_void = std::mem::transmute(GetProcAddress(dll, s!("nvapi_QueryInterface"))?);
        let get = |id| { let p = q(id); (!p.is_null()).then_some(p) };
        let init: extern "C" fn() -> i32 = std::mem::transmute(get(0x0150E828)?);
        let n = Self { create: std::mem::transmute::<*const c_void, Out>(get(0x0694D52E)?), load: std::mem::transmute::<*const c_void, Handle>(get(0x375DBD6B)?), destroy: std::mem::transmute::<*const c_void, Handle>(get(0xDAD9CFF8)?),
            find: std::mem::transmute::<*const c_void, Find>(get(0xEEE566B2)?), info: std::mem::transmute::<*const c_void, Info>(get(0x61CD6FD6)?) };
        (init() == 0).then_some(n)
    } }
    fn profile(&self, path: &str) -> Option<String> {
        let (mut s, mut prof) = (std::ptr::null_mut(), std::ptr::null_mut());
        if (self.create)(&mut s) != 0 { return None }
        let mut out = None;
        if (self.load)(s) == 0 {
            // The exe name alone is enough unless several profiles share it; then the full path decides.
            for cand in [path, file_of(path)] {
                let (mut a, mut p): (Box<App>, Box<Prof>) = unsafe { (Box::new_zeroed().assume_init(), Box::new_zeroed().assume_init()) };
                a.ver = size_of::<App>() as u32 | 4 << 16;
                p.ver = size_of::<Prof>() as u32 | 1 << 16;
                let mut n = wide(cand);
                n.resize(2048, 0);
                if (self.find)(s, n.as_mut_ptr(), &mut prof, &mut *a) != 0 { continue }
                if (self.info)(s, prof, &mut *p) == 0 { out = Some(text(&p.name)) }
                break;
            }
        }
        (self.destroy)(s);
        out.filter(|n| n != "Base Profile")
    }
}
pub fn profile_name(path: &str) -> String {
    static API: LazyLock<Option<NvApi>> = LazyLock::new(NvApi::open);
    if path.encode_utf16().count() >= 2047 { return String::new() }
    API.as_ref().and_then(|a| a.profile(path)).unwrap_or_default()
}

fn steam_name(path: &str) -> Option<String> {
    const COMMON: &str = "\\steamapps\\common\\";
    let k = path.to_ascii_lowercase().find(COMMON)?;
    let (apps, rest) = (&path[..k + 10], &path[k + COMMON.len()..]);
    let dir = rest.split('\\').next()?;
    for f in std::fs::read_dir(apps).into_iter().flatten().flatten() {
        let n = f.file_name().to_string_lossy().to_ascii_lowercase();
        if !n.starts_with("appmanifest_") || !n.ends_with(".acf") { continue }
        let mut t = Vec::new();
        if std::fs::File::open(f.path()).and_then(|f| f.take(8192).read_to_end(&mut t)).is_err() { continue }
        let t = String::from_utf8_lossy(&t);
        let val = |key: &str| t.split_once(key).and_then(|(_, r)| r.split('"').nth(1)).unwrap_or("").to_string();
        if val("\"installdir\"").to_lowercase() == dir.to_lowercase() { let n = val("\"name\""); return Some(if n.is_empty() { dir.into() } else { n }) }
    }
    Some(dir.into())
}
fn version_string(path: &str, field: &str) -> Option<String> { unsafe {
    let p = w(path);
    let n = GetFileVersionInfoSizeW(&p, None);
    if n == 0 { return None }
    let (mut b, mut v, mut k) = (vec![0u8; n as usize], std::ptr::null_mut(), 0);
    GetFileVersionInfoW(&p, None, n, b.as_mut_ptr() as _).ok()?;
    if !VerQueryValueW(b.as_ptr() as _, w!("\\VarFileInfo\\Translation"), &mut v, &mut k).as_bool() || k < 4 { return None }
    let [l, c] = *(v as *const [u16; 2]);
    if !VerQueryValueW(b.as_ptr() as _, &w(&format!("\\StringFileInfo\\{l:04x}{c:04x}\\{field}")), &mut v, &mut k).as_bool() || k < 2 { return None }
    Some(text(std::slice::from_raw_parts(v as *const u16, k as usize)))
} }

/// Windows keeps its own list of exes it has recognised as games.
fn game_bar_knows(path: &str) -> bool { unsafe {
    let mut k = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, w!("System\\GameConfigStore\\Children"), None, KEY_READ, &mut k).is_err() { return false }
    let (mut hit, mut i, path) = (false, 0, path.to_lowercase());
    while !hit {
        let (mut sub, mut n, mut v) = ([0u16; 128], 128, [0u16; 1024]);
        if RegEnumKeyExW(k, i, Some(PWSTR(sub.as_mut_ptr())), &mut n, None, None, None, None).is_err() { break }
        i += 1;
        let mut cb = size_of_val(&v) as u32;
        hit = RegGetValueW(k, PCWSTR(sub.as_ptr()), w!("MatchedExeFullPath"), RRF_RT_REG_SZ, None, Some(v.as_mut_ptr() as _), Some(&mut cb)).is_ok() && text(&v).to_lowercase() == path;
    }
    _ = RegCloseKey(k);
    hit
} }
fn ignored(path: &str) -> bool {
    const NAMES: &[&str] = &["explorer", "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "zen", "librewolf", "discord", "spotify", "steam", "steamwebhelper", "epicgameslauncher",
        "riotclientservices", "riotclientux", "riot client", "battle.net", "eadesktop", "ubisoftconnect", "upc", "galaxyclient", "code", "cursor", "devenv", "windowsterminal", "claude", "vlc", "mpv", "mpc-hc64", "mpc-be64",
        "potplayermini64", "obs64", "wallpaper32", "wallpaper64", "wallpaperservice32", "blender", "unity", "unity hub", "unrealeditor", "photoshop", "afterfx", "adobe premiere pro", "resolve", "snip", "simple clips", "nvidia app",
        "nvidia overlay", "photos", "microsoft.media.player", "video.ui", "powerpnt", "winword", "excel", "acrobat", "telegram", "whatsapp", "slack", "teams", "ms-teams", "zoom", "parsecd", "moonlight", "rainmeter", "lively"];
    let low = path.to_lowercase();
    let f = file_of(&low).trim_end_matches(".exe");
    if NAMES.contains(&f) || f.contains("crash") || f.contains("launcher") { return true }
    let mut b = [0u16; 261];
    unsafe { GetWindowsDirectoryW(Some(&mut b)) };
    low.starts_with(&(text(&b).to_lowercase() + "\\"))
}

/// The gallery folder for a program, and whether it is known to be a game.
pub fn folder_name(path: &str, hwnd: HWND) -> (String, bool) {
    let (gallery, low, stem, mut known) = (settings().gallery_dir.clone(), path.to_lowercase(), split_ext(file_of(path)).0, false);
    let prof = clean_name(&profile_name(path));
    let mut c = vec![prof.clone()];
    if ["javaw", "java"].contains(&stem.to_lowercase().as_str()) {
        let mut t = [0u16; 128];
        if !hwnd.is_invalid() { unsafe { GetWindowTextW(hwnd, &mut t) }; }
        if text(&t).to_lowercase().starts_with("minecraft") { c.insert(0, "Minecraft".into()); known = true }
    }
    c.extend([steam_name(path), version_string(path, "FileDescription"), version_string(path, "ProductName"), Some(stem.into())].into_iter().flatten().map(|s| clean_name(&s)));
    c.retain(|s| !s.is_empty());
    known |= ["\\steamapps\\common\\", "\\epic games\\", "\\riot games\\", "\\xboxgames\\", "\\gog games\\", "\\ea games\\", "\\ubisoft game launcher\\games\\", "\\hoyoplay\\games\\", "\\rockstar games\\"].iter().any(|k| low.contains(k)) || game_bar_knows(path);
    // Reuse a folder that is already there, even if it is spelled a little differently.
    let folders: Vec<String> = std::fs::read_dir(&gallery).into_iter().flatten().flatten().filter(|f| f.file_type().is_ok_and(|t| t.is_dir())).map(|f| f.file_name().to_string_lossy().into()).collect();
    for s in &c {
        let k = key(s);
        if k.chars().count() < 2 || ["desktop", "windows", "temp", "trimmed", "baseprofile"].contains(&k.as_str()) { continue }
        if is_dir(&format!("{gallery}\\{s}")) { return (s.clone(), known || *s == prof) }
        if let Some(f) = folders.iter().find(|f| key(f) == k) { return (f.clone(), known) }
    }
    (c.into_iter().next().unwrap_or("Desktop".into()), known)
}

// ---- skip list ---------------------------------------------------------------
pub fn skipped_games(s: &Settings) -> Vec<String> { s.skip_games.split('|').filter(|g| !g.is_empty()).map(Into::into).collect() }
pub fn is_skipped(s: &Settings, game: &str) -> bool { if s.skip_games.is_empty() { return false } let k = key(game); skipped_games(s).iter().any(|g| key(g) == k) }
pub fn set_skipped(s: &mut Settings, game: &str, on: bool) {
    let (k, mut v) = (key(game), skipped_games(s));
    v.retain(|g| key(g) != k);
    if on { v.push(game.into()) }
    s.skip_games = v.join("|");
}

// ---- tracking ----------------------------------------------------------------
#[derive(Clone)]
pub struct Target { /** Gallery folder */ pub name: String, pub monitor: HMONITOR, pub hwnd: HWND, /** A game is running */ pub game: bool, /** ...and it has focus */ pub foreground: bool, /** Its process */ pub pid: u32 }
unsafe impl Send for Target {}
impl Default for Target { fn default() -> Self { Self::new() } }
impl Target { const fn new() -> Self { Self { name: String::new(), monitor: HMONITOR(std::ptr::null_mut()), hwnd: HWND(std::ptr::null_mut()), game: false, foreground: false, pid: 0 } } }
static TARGET: Mutex<Target> = Mutex::new(Target::new());
pub fn target() -> Target { lock(&TARGET).clone() }

pub fn monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL { unsafe { (*(l.0 as *mut Vec<HMONITOR>)).push(m) }; true.into() }
    let mut v = Vec::new();
    unsafe { _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut v as *mut _ as isize)) };
    v
}
/// 1-based; none when there is no such screen.
pub fn monitor_by_index(n: i32) -> Option<HMONITOR> { if n < 1 { None } else { monitors().get(n as usize - 1).copied() } }
pub fn monitor_info(m: HMONITOR) -> MONITORINFO { let mut i = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() }; unsafe { _ = GetMonitorInfoW(m, &mut i) }; i }
fn covers_screen(h: HWND) -> bool {
    let (mut r, m) = (RECT::default(), monitor_info(unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) }).rcMonitor);
    unsafe { _ = GetWindowRect(h, &mut r) };
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom && unsafe { GetWindowLongW(h, GWL_STYLE) } as u32 & WS_CAPTION.0 == 0
}

#[derive(Clone)]
struct Program { name: String, known: bool, ignored: bool }
struct Tracker { cache: HashMap<String, Program>, cur: Target, pid: u32, process: HANDLE }
thread_local! { static TRACKER: RefCell<Tracker> = RefCell::new(Tracker { cache: HashMap::new(), cur: Target { name: "Desktop".into(), ..Target::new() }, pid: 0, process: HANDLE::default() }) }
/// Looks at the window in front. UI thread only.
pub fn update_target() { TRACKER.with_borrow_mut(|t| unsafe {
    let (h, mut pid, mut code) = (GetForegroundWindow(), 0, STILL_ACTIVE.0 as u32);
    GetWindowThreadProcessId(h, Some(&mut pid));
    if !t.process.is_invalid() { _ = GetExitCodeProcess(t.process, &mut code) }
    if code != STILL_ACTIVE.0 as u32 { _ = CloseHandle(t.process); t.process = HANDLE::default(); t.pid = 0; t.cur = Target { name: "Desktop".into(), ..Target::new() }; log!("game: closed") }
    t.cur.foreground = t.pid != 0 && pid == t.pid;
    if t.cur.foreground { t.cur.hwnd = h }
    else if !h.is_invalid() && pid != 0 && pid != GetCurrentProcessId() && let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) { t.look(h, pid, p) }
    let mon = monitor_by_index(settings().display)
        .or_else(|| (t.cur.game && IsWindow(Some(t.cur.hwnd)).as_bool() && !IsIconic(t.cur.hwnd).as_bool()).then(|| MonitorFromWindow(t.cur.hwnd, MONITOR_DEFAULTTONEAREST)))
        .unwrap_or_else(|| MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY));
    t.cur.monitor = mon;
    *lock(&TARGET) = t.cur.clone();
}) }
impl Tracker {
    /// A program that isn't the current game came to the front. Takes over `p`.
    fn look(&mut self, h: HWND, pid: u32, p: HANDLE) { unsafe {
        let (mut b, mut n) = ([0u16; 2048], 2048);
        if QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n).is_ok() {
            let path = text(&b);
            if path.contains("\\java") { self.cache.remove(&path); } // named by window title, which can arrive late
            let i = self.cache.entry(path.clone()).or_insert_with(|| if ignored(&path) { Program { name: String::new(), known: false, ignored: true } } else { let (name, known) = folder_name(&path, h); Program { name, known, ignored: false } }).clone();
            if !i.ignored && (i.known || covers_screen(h)) { // unknown program covering a whole screen: treat it as a game
                if !self.process.is_invalid() { _ = CloseHandle(self.process) }
                (self.process, self.pid) = (p, pid);
                log!("game: {} ({})", i.name, file_of(&path));
                self.cur = Target { name: i.name, hwnd: h, game: true, foreground: true, pid, ..self.cur };
                return;
            }
        }
        _ = CloseHandle(p);
    } }
}
