//! Finds new versions on GitHub and puts them in place. Looks after the start and when the overlay opens, a few times a
//! day at most and not at all if that is turned off; downloads and installs only on a click.
use crate::common::*;
use crate::settings::settings;
use crate::{app, log, setup};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, Ordering::Relaxed};
use windows::Data::Json::*;
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
use windows::core::*;

/// From Cargo.toml, unless build.ps1 was told otherwise.
pub const VERSION: &str = match option_env!("SIMPLE_CLIPS_VERSION") { Some(v) => v, None => env!("CARGO_PKG_VERSION") };
/// `repository` in Cargo.toml: https://github.com/owner/name. Empty turns the updates off.
pub const REPO: &str = env!("CARGO_PKG_REPOSITORY");
/// The file in a release to look for.
const FILE: &str = "simple-clips-setup.exe";
/// A stand-in for GitHub, only in test builds.
const TEST_API: Option<&str> = option_env!("SIMPLE_CLIPS_TEST_API");
fn repo() -> &'static str { REPO.trim_end_matches('/').trim_end_matches(".git").strip_prefix("https://github.com/").unwrap_or("") }
pub fn owner() -> &'static str { repo().split('/').next().unwrap_or("") }
pub fn available() -> bool { !repo().is_empty() || TEST_API.is_some() }

#[derive(Clone, PartialEq)]
pub struct Release { pub version: String, url: String, size: u64, sha: String }
#[derive(Clone, PartialEq)]
pub enum State { Unknown, Checking, Latest, New(Release), /** Percent */ Getting(u32), Failed(String) }
static STATE: Mutex<State> = Mutex::new(State::Unknown);
static CHECKED: AtomicI64 = AtomicI64::new(0);
/// Started by an update.
pub static UPDATED: AtomicBool = AtomicBool::new(false);
/// Whether the overlay was open before the update: -1 it wasn't, 0 it was, more is the game that was minimised for it, and
/// -2 is an update from 1.0.4 or older, which didn't say.
pub static REOPEN: AtomicIsize = AtomicIsize::new(-2);
pub fn state() -> State { lock(&STATE).clone() }
fn set(s: State) { *lock(&STATE) = s; post(main_window(), WM_APP_REDRAW, 0, 0); }

fn parts(v: &str) -> Option<[u32; 3]> { let mut o = [0; 3]; let v = v.trim().trim_start_matches(['v', 'V']); for (i, p) in v.split('.').enumerate() { *o.get_mut(i)? = p.parse().ok()? } Some(o) }
pub fn newer(v: &str, than: &str) -> bool { match (parts(v), parts(than)) { (Some(a), Some(b)) => a > b, _ => false } }

struct Net(*mut core::ffi::c_void);
impl Drop for Net { fn drop(&mut self) { if !self.0.is_null() { unsafe { _ = WinHttpCloseHandle(self.0) } } } }
/// Reads an address into memory; `progress` hears how many bytes there are so far.
fn fetch(url: &str, limit: usize, progress: &dyn Fn(usize)) -> std::result::Result<Vec<u8>, String> { unsafe {
    let offline = || "Can't reach GitHub".to_string();
    let (secure, rest) = match url.split_once("://") { Some(("https", r)) => (true, r), Some(("http", r)) if TEST_API.is_some() => (false, r), _ => return Err(offline()) };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = host.split_once(':').map_or((host, if secure { 443 } else { 80 }), |(h, p)| (h, p.parse().unwrap_or(0)));
    let net = Net(WinHttpOpen(w!("simple-clips"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None, 0));
    _ = WinHttpSetTimeouts(net.0, 10000, 10000, 15000, 20000);
    let site = Net(WinHttpConnect(net.0, &w(host), port, 0));
    let ask = Net(WinHttpOpenRequest(site.0, w!("GET"), &w(path), None, None, std::ptr::null(), if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) }));
    if ask.0.is_null() { return Err(offline()) }
    WinHttpSendRequest(ask.0, None, None, 0, 0, 0).and_then(|_| WinHttpReceiveResponse(ask.0, std::ptr::null_mut())).map_err(|e| { log!("update: {url} {}", Hr(&e)); offline() })?;
    let (mut code, mut n) = (0u32, 4u32);
    _ = WinHttpQueryHeaders(ask.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, None, Some(&mut code as *mut _ as _), &mut n, std::ptr::null_mut());
    match code { 200 => {} 404 => return Err("No release found".into()), 403 | 429 => return Err("GitHub is busy. Try again later".into()), _ => { log!("update: {url} answered {code}"); return Err(offline()) } }
    let (mut out, mut b) = (Vec::new(), vec![0u8; 65536]);
    loop {
        let mut n = 0;
        WinHttpReadData(ask.0, b.as_mut_ptr() as _, b.len() as u32, &mut n).map_err(|_| "The connection was lost".to_string())?;
        if n == 0 { return Ok(out) }
        out.extend_from_slice(&b[..n as usize]);
        if out.len() > limit { return Err("The download is too large".into()) }
        progress(out.len());
    }
} }
fn sha256(b: &[u8]) -> String { let mut h = [0u8; 32]; unsafe { _ = BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, b, &mut h) }; h.iter().map(|b| format!("{b:02x}")).collect() }

fn latest() -> std::result::Result<Release, String> {
    let url = TEST_API.map_or_else(|| format!("https://api.github.com/repos/{}/releases/latest", repo()), str::to_string);
    let raw = fetch(&url, 4 << 20, &|_| {})?;
    (|| {
        let j = JsonObject::Parse(&w(&String::from_utf8_lossy(&raw)))?;
        let version = j.GetNamedString(h!("tag_name"))?.to_string_lossy().trim_start_matches(['v', 'V']).to_string();
        let mut r = Release { version, url: String::new(), size: 0, sha: String::new() };
        let files = j.GetNamedArray(h!("assets"))?;
        for i in 0..files.Size()? {
            let f = files.GetObjectAt(i)?;
            if f.GetNamedString(h!("name"))? != FILE { continue }
            r.url = f.GetNamedString(h!("browser_download_url"))?.to_string_lossy();
            r.size = f.GetNamedNumber(h!("size"))? as u64;
            r.sha = f.GetNamedString(h!("digest")).unwrap_or_default().to_string_lossy().strip_prefix("sha256:").unwrap_or("").to_lowercase();
        }
        Ok::<_, Error>(r)
    })().inspect(|r| log!("update: the latest version is {}", r.version)).map_err(|e| { log!("update: unexpected answer {}", Hr(&e)); "GitHub sent an unexpected answer".into() })
}
/// The first look, once signing in to Windows has settled down.
pub fn check_soon() { std::thread::spawn(|| { sleep(20_000); check(false) }); }
/// `asked`: someone clicked, so problems are worth showing.
pub fn check(asked: bool) {
    if !available() || matches!(state(), State::Checking | State::Getting(_)) { return }
    let t = now();
    if !asked && (!settings().auto_update || CHECKED.load(Relaxed) != 0 && t - CHECKED.load(Relaxed) < 6 * 3600 * HNS || matches!(state(), State::New(_))) { return }
    CHECKED.store(t, Relaxed);
    if asked { set(State::Checking) }
    std::thread::spawn(move || {
        let _com = Com::mta();
        let r = latest();
        if matches!(state(), State::Getting(_)) { return }
        set(match r {
            Ok(r) if newer(&r.version, VERSION) => if r.url.is_empty() { State::Failed(format!("Version {} has no setup file yet", r.version)) } else { State::New(r) },
            Ok(_) => State::Latest,
            Err(e) if asked => State::Failed(e),
            Err(e) => { log!("update: {e}"); CHECKED.store(t - 6 * 3600 * HNS + 600 * HNS, Relaxed); State::Unknown } // maybe not online yet: again in 10 minutes
        })
    });
}

pub fn file_version(p: &str) -> Option<String> { unsafe {
    let n = GetFileVersionInfoSizeW(&w(p), None);
    let mut b = vec![0u8; n as usize];
    GetFileVersionInfoW(&w(p), None, n, b.as_mut_ptr() as _).ok()?;
    let (mut f, mut n) = (std::ptr::null_mut::<core::ffi::c_void>(), 0);
    if !VerQueryValueW(b.as_ptr() as _, w!("\\"), &mut f, &mut n).as_bool() || f.is_null() { return None }
    let f = &*(f as *const VS_FIXEDFILEINFO);
    Some(format!("{}.{}.{}", f.dwFileVersionMS >> 16, f.dwFileVersionMS & 0xffff, f.dwFileVersionLS >> 16))
} }
/// The exe this one replaced, still there because it was running.
pub fn old_exe() -> String { format!("{}.old.exe", exe_path().trim_end_matches(".exe")) }
fn get(r: &Release) -> std::result::Result<(), String> {
    let base = if TEST_API.is_some() { "http://".into() } else { format!("https://github.com/{}/", repo()) };
    if !r.url.to_lowercase().starts_with(&base.to_lowercase()) { return Err("The download isn't on GitHub".into()) }
    let shown = std::cell::Cell::new(0);
    let b = fetch(&r.url, 200 << 20, &|n| { let k = (n as u64 * 100 / r.size.max(1)).min(100) as u32; if shown.replace(k) != k { set(State::Getting(k)) } })?;
    if b.len() as u64 != r.size || (!r.sha.is_empty() && sha256(&b) != r.sha) { return Err("The download is damaged. Try again".into()) }
    let b = setup::unpack(b).ok_or("The download isn't a simple clips setup file")?;
    let (exe, old) = (exe_path(), old_exe());
    let fresh = format!("{}.new.exe", exe.trim_end_matches(".exe"));
    let no = || format!("Can't write to {}", app_dir());
    let drop_it = |e: String| { _ = delete_file(&fresh); e };
    std::fs::write(&fresh, b).map_err(|_| drop_it(no()))?;
    if !file_version(&fresh).is_some_and(|v| newer(&v, VERSION)) { return Err(drop_it(format!("The file for {} isn't a newer version", r.version))) } // or it would be offered again and again
    // A running program can be renamed but not replaced.
    unsafe { MoveFileExW(&w(&exe), &w(&old), MOVEFILE_REPLACE_EXISTING) }.map_err(|_| drop_it(no()))?;
    if move_file(&fresh, &exe).is_err() { _ = move_file(&old, &exe); return Err(drop_it(no())) }
    Ok(())
}
/// Downloads the new version, puts it in place of this one and starts it.
pub fn install(r: Release) {
    if matches!(state(), State::Getting(_)) { return }
    set(State::Getting(0));
    std::thread::spawn(move || {
        if let Err(e) = get(&r) { log!("update: {e}"); return set(State::Failed(e)) }
        log!("update: {VERSION} -> {}", r.version);
        setup::note_version(&r.version);
        let open = unsafe { SendMessageW(main_window(), WM_APP_REOPEN, None, None) }.0;
        let mut args = format!("--background --updated --reopen {open} --after {}", unsafe { GetCurrentProcessId() });
        let mut mine = std::env::args().skip(1);
        while let Some(a) = mine.next() { match a.as_str() { "--config" => if let Some(c) = mine.next() { args += &format!(" --config \"{c}\"") }, "--visible-to-capture" | "--no-focus" => args += &format!(" {a}"), _ => {} } }
        setup::start(&exe_path(), &args);
        app::send(app::Cmd::Quit);
    });
}
