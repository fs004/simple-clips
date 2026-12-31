//! Helpers used everywhere: the clock, the log, and text and file basics.
use std::fmt::Arguments;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use windows::Win32::Foundation::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Performance::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

pub const HNS: i64 = 10_000_000; // one second in the units used for all times

/// Time in 100 ns units, on the same clock WASAPI reports.
pub fn now() -> i64 {
    static FREQ: LazyLock<i64> = LazyLock::new(|| { let mut f = 0; unsafe { _ = QueryPerformanceFrequency(&mut f) }; f.max(1) });
    let (mut c, f) = (0, *FREQ);
    unsafe { _ = QueryPerformanceCounter(&mut c) };
    c / f * HNS + c % f * HNS / f
}

pub fn sleep(ms: u32) { unsafe { Sleep(ms) } }

/// A poisoned lock can't happen: a panic ends the program.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// Windows wants UTF-16.
pub fn w(s: &str) -> HSTRING { HSTRING::from(s) }
pub fn wide(s: &str) -> Vec<u16> { s.encode_utf16().collect() }
/// Text from a fixed buffer, up to its terminator.
pub fn text(b: &[u16]) -> String { String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]) }
/// Text Windows allocated for us.
pub fn take_text(p: PWSTR) -> String { unsafe { let s = if p.is_null() { String::new() } else { p.to_string().unwrap_or_default() }; CoTaskMemFree(Some(p.0 as _)); s } }

pub fn app_dir() -> &'static str {
    static DIR: LazyLock<String> = LazyLock::new(|| { let mut b = [0u16; 1024]; unsafe { GetModuleFileNameW(None, &mut b) }; dir_of(&text(&b)).to_string() });
    &DIR
}
pub fn exe_path() -> String { let mut b = [0u16; 1024]; unsafe { GetModuleFileNameW(None, &mut b) }; text(&b) }
pub fn dir_of(p: &str) -> &str { p.rfind('\\').map_or("", |k| &p[..k]) }
pub fn file_of(p: &str) -> &str { p.rfind('\\').map_or(p, |k| &p[k + 1..]) }
/// File name without its extension, and the extension with its dot.
pub fn split_ext(n: &str) -> (&str, &str) { n.rfind('.').map_or((n, ""), |k| n.split_at(k)) }

pub fn attributes(p: &str) -> Option<u32> { let a = unsafe { GetFileAttributesW(&w(p)) }; (a != INVALID_FILE_ATTRIBUTES).then_some(a) }
pub fn is_dir(p: &str) -> bool { attributes(p).is_some_and(|a| a & FILE_ATTRIBUTE_DIRECTORY.0 != 0) }
pub fn ensure_dir(p: &str) -> bool {
    if attributes(p).is_some() { return is_dir(p); }
    let up = dir_of(p);
    if p.rfind('\\').is_none_or(|k| k < 3) && up.len() > 2 { return false; }
    if up.len() > 2 && !ensure_dir(up) { return false; }
    unsafe { CreateDirectoryW(&w(p), None).is_ok() || GetLastError() == ERROR_ALREADY_EXISTS }
}
/// Moves without replacing anything.
pub fn move_file(from: &str, to: &str) -> Result<()> { unsafe { MoveFileExW(&w(from), &w(to), MOVE_FILE_FLAGS(0)) } }
pub fn delete_file(p: &str) -> Result<()> { unsafe { DeleteFileW(&w(p)) } }
pub fn is_code(e: &Error, c: WIN32_ERROR) -> bool { e.code() == c.to_hresult() }
pub fn free_space(dir: &str) -> Option<u64> { let mut f = 0; unsafe { GetDiskFreeSpaceExW(&w(dir), Some(&mut f), None, None) }.ok().map(|_| f) }

/// An open file that closes itself.
pub struct File(pub HANDLE);
unsafe impl Send for File {}
unsafe impl Sync for File {}
impl File {
    pub fn write(&self, b: &[u8]) -> bool { let mut n = 0; unsafe { WriteFile(self.0, Some(b), Some(&mut n), None).is_ok() && n as usize == b.len() } }
}
impl Drop for File { fn drop(&mut self) { unsafe { _ = CloseHandle(self.0) } } }

pub fn log_line(a: Arguments) {
    static OUT: LazyLock<Mutex<Option<File>>> = LazyLock::new(|| {
        let p = format!("{}\\simple clips.log", app_dir());
        if std::fs::metadata(&p).is_ok_and(|m| m.len() > 512 * 1024) { unsafe { _ = MoveFileExW(&w(&p), &w(&format!("{p}.old")), MOVEFILE_REPLACE_EXISTING) }; }
        Mutex::new(unsafe { CreateFileW(&w(&p), FILE_APPEND_DATA.0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_ALWAYS, FILE_FLAGS_AND_ATTRIBUTES(0), None) }.ok().map(File))
    });
    let t = unsafe { GetLocalTime() };
    let s = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}  {a}\r\n", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds);
    if let Some(f) = &*lock(&OUT) { f.write(s.as_bytes()); }
}
#[macro_export]
macro_rules! log { ($($a:tt)*) => { $crate::common::log_line(format_args!($($a)*)) } }
/// A Windows error, printed the way it can be looked up.
pub struct Hr<'a>(pub &'a Error);
impl std::fmt::Display for Hr<'_> { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "0x{:08x}", self.0.code().0 as u32) } }

/// Lets a COM object that is safe to use from any thread be handed to one.
pub struct Any<T>(T);
unsafe impl<T> Send for Any<T> {}
impl<T> Any<T> { pub fn new(t: T) -> Self { Self(t) } pub fn take(self) -> T { self.0 } }

/// COM for the length of a worker thread.
pub struct Com;
impl Com { pub fn mta() -> Self { unsafe { _ = CoInitializeEx(None, COINIT_MULTITHREADED) }; Com } pub fn sta() -> Self { unsafe { _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED) }; Com } }
impl Drop for Com { fn drop(&mut self) { unsafe { CoUninitialize() } } }
pub fn name_thread(n: &str) { unsafe { _ = SetThreadDescription(GetCurrentThread(), &w(n)) } }

pub fn media_type() -> Result<IMFMediaType> { unsafe { MFCreateMediaType() } }
pub fn attributes_store(n: u32) -> Result<IMFAttributes> { let mut a = None; unsafe { MFCreateAttributes(&mut a, n)? }; a.ok_or(Error::from(E_POINTER)) }

// ---- the window everything reports to --------------------------------------
static MAIN: AtomicIsize = AtomicIsize::new(0);
pub fn main_window() -> HWND { HWND(MAIN.load(Ordering::Relaxed) as _) }
pub fn set_main_window(h: HWND) { MAIN.store(h.0 as isize, Ordering::Relaxed) }
pub fn post(h: HWND, m: u32, a: usize, b: isize) -> bool { unsafe { PostMessageW(Some(h), m, WPARAM(a), LPARAM(b)).is_ok() } }
/// Sends a message that owns `v`; whoever handles it takes it back with `Box::from_raw`.
pub fn post_box<T: Send>(h: HWND, m: u32, a: usize, v: Box<T>) { let p = Box::into_raw(v); if !post(h, m, a, p as isize) { drop(unsafe { Box::from_raw(p) }) } }

pub const WM_APP_TRAY: u32 = WM_APP + 1;
pub const WM_APP_TOAST: u32 = WM_APP + 2;
pub const WM_APP_CMD: u32 = WM_APP + 3;
pub const WM_APP_RECENTS: u32 = WM_APP + 4;
pub const WM_APP_PICTURE: u32 = WM_APP + 5;
pub const WM_APP_REFRESH: u32 = WM_APP + 6;
pub const WM_APP_CLIPBOARD: u32 = WM_APP + 7;
pub const WM_APP_REDRAW: u32 = WM_APP + 8;
pub const WM_APP_REOPEN: u32 = WM_APP + 9;

pub fn hinstance() -> HINSTANCE { unsafe { GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).unwrap_or_default() } }

/// A picture, 4 bytes per pixel (BGRA), top row first.
#[derive(Default, Clone)]
pub struct Image { pub w: i32, pub h: i32, pub px: Vec<u8> }
