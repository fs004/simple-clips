//! Hotkeys, the tray icon, saving: what ties the parts together.
use crate::audio::{AUDIO, render_audio};
use crate::common::*;
use crate::games::*;
use crate::gfx::*;
use crate::image::*;
use crate::log;
use crate::mp4::*;
use crate::ring::{RING, StreamConfig};
use crate::settings::*;
use crate::sound::Sound;
use crate::toast::{self, Sign, Toast};
use crate::video::*;
use crate::{menu, preview, sidebar};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::*};
use std::sync::{Arc, LazyLock, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

#[derive(Clone, Copy, PartialEq)]
pub enum Cmd { Save = 1, Sidebar, Toggle, Mic, Record, Shot, Quit, RecStop, RecDone, Autostart }
const CMDS: [Cmd; 10] = [Cmd::Save, Cmd::Sidebar, Cmd::Toggle, Cmd::Mic, Cmd::Record, Cmd::Shot, Cmd::Quit, Cmd::RecStop, Cmd::RecDone, Cmd::Autostart];
const KEYS: usize = 6;
/// Does it on the UI thread, from any thread.
pub fn send(c: Cmd) { post(main_window(), WM_APP_CMD, c as usize, 0); }

/// Test switches: screenshots can see the overlay, and the overlay never takes the focus.
static VISIBLE: AtomicBool = AtomicBool::new(false);
static TEST: AtomicBool = AtomicBool::new(false);
pub fn visible_to_capture() -> bool { VISIBLE.load(Relaxed) }
pub fn testing() -> bool { TEST.load(Relaxed) }
pub fn set_testing(visible: bool) { TEST.store(true, Relaxed); if visible { VISIBLE.store(true, Relaxed) } }

static SAVING: AtomicBool = AtomicBool::new(false);
static JOBS: AtomicI32 = AtomicI32::new(0);

/// What only the UI thread knows.
#[derive(Default)]
struct State {
    config: RefCell<String>, taskbar: Cell<u32>, engine: Cell<bool>, /** Restart the engine once the recording is over */ later: Cell<bool>, running: RefCell<Arc<Settings>>,
    /// Shortcuts another program owns, whose keys we watch
    soft: [Cell<u32>; KEYS], soft_down: [Cell<bool>; KEYS],
    /// The last game that was clipped. With desktop capture off the buffer holds only that, also just after it was closed.
    last_game: RefCell<String>,
}
keep!(state: State = State::default());

// ---- tray --------------------------------------------------------------------
fn tray(op: NOTIFY_ICON_MESSAGE) { unsafe {
    let (on, rec) = (settings().replay_on, REC.active());
    let mut n = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: main_window(), uID: 1, uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP, uCallbackMessage: WM_APP_TRAY, ..Default::default() };
    n.hIcon = LoadImageW(Some(hinstance()), PCWSTR(if rec { 3 } else if on { 1 } else { 2 } as _), IMAGE_ICON, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), LR_SHARED).map(|h| HICON(h.0)).unwrap_or_default();
    let tip = wide(if rec { "simple clips: recording" } else if on { "simple clips: Instant Replay is on" } else { "simple clips: Instant Replay is off" });
    n.szTip[..tip.len()].copy_from_slice(&tip);
    _ = Shell_NotifyIconW(op, &n);
    if op == NIM_ADD { n.Anonymous.uVersion = NOTIFYICON_VERSION_4; _ = Shell_NotifyIconW(NIM_SETVERSION, &n) }
} }

// ---- engine ------------------------------------------------------------------
fn start_engine() {
    let s = settings();
    *state().running.borrow_mut() = s.clone();
    RING.set_length(s.length_sec); RING.start(&s.temp_dir, s.replay_on); AUDIO.start(true); VIDEO.start();
    state().engine.set(true); state().later.set(false);
}
fn stop_engine() { VIDEO.stop(); AUDIO.stop(); RING.stop(); state().engine.set(false) }
/// The engine runs while either the replay buffer or a recording needs it.
fn sync_engine(restart: bool) {
    let (replay, rec) = (settings().replay_on, REC.active());
    if !replay && !rec { if state().engine.get() { stop_engine() } return }
    if !state().engine.get() { return start_engine() }
    if restart { if rec { state().later.set(true) } else { stop_engine(); return start_engine() } } // never cut a recording in half for a settings change
    RING.set_buffering(replay);
}
fn persist(s: Settings) { let p = state().config.borrow().clone(); if !s.save(&p) { log!("settings: can't write {p}") } set_settings(s) }

pub fn set_replay(on: bool) {
    let mut s = (*settings()).clone();
    if s.replay_on == on { return }
    s.replay_on = on;
    persist(s); sync_engine(false);
    log!("replay: {}", if on { "on" } else { "off" });
    tray(NIM_MODIFY);
    if on { Toast::new(Sign::On, "Instant Replay is on").sound(Sound::On) } else { Toast::new(Sign::Off, "Instant Replay is off").sound(Sound::Off) }.post();
    sidebar::refresh();
}
pub fn set_mic(on: bool, tell: bool) {
    let mut s = (*settings()).clone();
    s.mic_on = on;
    persist(s);
    if tell { if on { Toast::new(Sign::Mic, "Microphone is on") } else { Toast::new(Sign::MicOff, "Microphone is off") }.post() }
    sidebar::refresh();
}
/// Changes that need a new encoder wait until the clicking stops, so going through the options restarts it once, or not at all.
fn needs_restart(o: &Settings, n: &Settings) -> bool { o.height != n.height || o.fps != n.fps || o.codec != n.codec || o.bitrate != n.bitrate || o.separate_tracks != n.separate_tracks || o.aspect != n.aspect || o.temp_dir != n.temp_dir }
fn restart_now() { unsafe { _ = KillTimer(Some(main_window()), 3) }; let changed = needs_restart(&state().running.borrow(), &settings()); if state().engine.get() && changed { sync_engine(true) } }
/// Stores, persists, restarts what changed.
pub fn apply(n: Settings) {
    let o = settings();
    persist(n);
    let n = settings();
    RING.set_length(n.length_sec);
    if keys_of(&o) != keys_of(&n) { hotkeys(true) }
    if needs_restart(&o, &n) { unsafe { SetTimer(Some(main_window()), 3, 600, None) }; }
    if o.display != n.display { update_target() }
    if o.gallery_dir != n.gallery_dir { sidebar::recents_changed() }
    if o.overlay != n.overlay { set_overlay_capture(n.overlay) }
    if o.accent != n.accent { preview::refresh() }
}

/// Shared by clips and recordings; NVIDIA's first clip of a session is .02
fn next_no(name: &str) -> u32 { static ALL: LazyLock<Mutex<HashMap<String, u32>>> = LazyLock::new(Default::default); let mut m = lock(&ALL); let n = m.entry(name.into()).or_insert(1); *n += 1; *n }
fn capture_name() -> String { update_target(); let t = target(); if t.game && !unsafe { IsIconic(t.hwnd) }.as_bool() { t.name } else { "Desktop".into() } }
fn length(sec: f64) -> String { let n = (sec + 0.005) as i64; if n >= 3600 { format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60) } else { format!("{}:{:02}", n / 60, n % 60) } }
pub fn warn(t: &str, sub: &str) { log!("warning: {t}"); Toast::new(Sign::Warn, t).sub(sub).post() }
/// Moves a finished file to dir\stem.no.ext, counting up if that name is taken.
fn place(tmp: &str, dir: &str, stem: &str, mut no: u32, ext: &str) -> Option<String> {
    loop {
        let out = format!("{dir}\\{stem}.{no:02}{ext}");
        match move_file(tmp, &out) { Ok(()) => return Some(out), Err(e) if is_code(&e, ERROR_ALREADY_EXISTS) || is_code(&e, ERROR_FILE_EXISTS) => no += 1, Err(_) => return None }
    }
}
fn stamp(name: &str, t: &SYSTEMTIME) -> String { format!("{name} {:04}.{:02}.{:02} - {:02}.{:02}.{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond) }
fn local_time() -> SYSTEMTIME { unsafe { GetLocalTime() } }
fn over_limit(s: &Settings) -> bool { s.disk_limit_on && sidebar::gallery_bytes() >= (s.disk_limit_gb as u64) << 30 }

// ---- saving ------------------------------------------------------------------
fn note_game() { let (t, mut last) = (target(), state().last_game.borrow_mut()); if t.game && t.name != *last && !is_skipped(&settings(), &t.name) { *last = t.name } }
pub fn save_clip() {
    let s = settings();
    if !s.replay_on { return Toast::new(Sign::Off, "Instant Replay is off").sub(if s.hk_toggle != 0 { format!("Press {} to turn it on", sidebar::hotkey_text(s.hk_toggle)) } else { String::new() }).post() }
    update_target(); note_game();
    let t = target();
    if !s.desktop_capture && t.game && !REC.active() && is_skipped(&s, &t.name) { return Toast::new(Sign::Off, format!("Not clipping {}", t.name)).sub("It's in Video > Skipped games").post() }
    // A game that was closed a moment ago can still be saved.
    if !s.desktop_capture && !t.game && !REC.active() && VIDEO.idle.load(Relaxed) && now() - RING.last_video() > s.length_sec as i64 * HNS { return Toast::new(Sign::Off, "No game is running").sub("To clip the desktop too, turn on Video > Desktop capture").post() }
    if SAVING.swap(true, SeqCst) { return }
    let (at, lt, mut name) = (now(), local_time(), capture_name());
    if !s.desktop_capture && !REC.active() && name == "Desktop" && !state().last_game.borrow().is_empty() { name = state().last_game.borrow().clone() }
    let no = next_no(&name);
    std::thread::spawn(move || {
        let _com = Com::mta();
        Toast::new(Sign::Saving, "Saving Instant Replay").post();
        AUDIO.hurry();
        let thumb = VIDEO.grab_thumb(250);
        for _ in 0..40 { if VIDEO.idle.load(Relaxed) || (RING.last_video() >= at && now() - at >= 3_000_000) { break } sleep(20) } // let the last moments reach the buffer
        match write_clip(&s, &name, at, &lt, no) {
            Ok((file, sec, sound)) => {
                log!("saved {file} ({sec:.1} s, {:.0} ms, {sound:.0} of it sound)", (now() - at) as f64 / 1e4);
                post(main_window(), WM_APP_REFRESH, 0, 0);
                Toast::new(Sign::On, "Instant Replay saved").sub(format!("{name}  ·  {}", length(sec))).thumb(thumb).sound(Sound::Saved).post();
            }
            Err(e) => { log!("save failed: {e}"); Toast::new(Sign::Warn, e).post() }
        }
        SAVING.store(false, SeqCst);
    });
}
fn write_clip(s: &Settings, name: &str, at: i64, lt: &SYSTEMTIME, no: u32) -> std::result::Result<(String, f64, f64), String> {
    let dir = format!("{}\\{name}", s.gallery_dir);
    ensure_dir(&dir);
    if over_limit(s) { return Err(format!("Clip not saved: the {} GB disk limit is reached", s.disk_limit_gb)) }
    // Idle, because the game was closed: the last moments of it can still be saved for as long as a clip is.
    let end = if VIDEO.idle.load(Relaxed) { at.min(RING.last_video()) } else { at };
    if at - end > s.length_sec as i64 * HNS { return Err("Nothing recorded yet".into()) }
    let (mut pk, cfg) = RING.snapshot(end, s.length_sec).ok_or("Nothing recorded yet")?;
    let t = now();
    unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) }; // the game goes first
    if !render_audio(&mut pk, &cfg, end) { log!("audio: this clip has no sound") }
    unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) };
    let sound = (now() - t) as f64 / 1e4;
    let need: u64 = pk.iter().map(|p| p.size as u64).sum();
    let mut video = pk.iter().filter(|p| p.track == 0).map(|p| p.ts);
    let first = video.next().unwrap_or(0);
    let sec = (video.next_back().unwrap_or(first) - first) as f64 / 1e7 + 1. / cfg.fps.max(1) as f64;
    if free_space(&dir).is_some_and(|f| f < need + (64 << 20)) { return Err("Clip not saved: the disk is full".into()) }
    // Written under a temporary name first, so a half-finished file never shows up in the gallery.
    let tmp = format!("{dir}\\~clip-{}.tmp", std::process::id());
    write_mp4(&tmp, &pk, &cfg)?;
    match place(&tmp, &dir, &stamp(name, lt), no, ".DVR.mp4") { Some(f) => Ok((f, sec, sound)), None => { _ = delete_file(&tmp); Err(format!("Couldn't save to {dir}")) } }
}

// ---- recording ---------------------------------------------------------------
struct Recording { time: SYSTEMTIME, name: String, thumb: Image }
static RECORDING: LazyLock<Mutex<Recording>> = LazyLock::new(|| Mutex::new(Recording { time: SYSTEMTIME::default(), name: String::new(), thumb: Image::default() }));
static STOPPING: AtomicBool = AtomicBool::new(false);
static STARTING: AtomicBool = AtomicBool::new(false);

fn stop_recording() {
    if !REC.active() || STOPPING.swap(true, SeqCst) { return }
    std::thread::spawn(|| { let t = VIDEO.grab_thumb(200); lock(&RECORDING).thumb = t; REC.stop() });
}
/// A recording is being written to the disk. Worker thread.
pub fn recording_began() { if STARTING.swap(false, SeqCst) { Toast::new(Sign::Rec, "Recording started").sound(Sound::RecStart).post() } }
/// A recording file is complete, or `tmp` is empty and there is none. `last` is false when a file ended early (new settings,
/// sleep) and recording goes on. Worker thread.
pub fn recording_file(tmp: &str, sec: f64, err: &str, last: bool) {
    let (name, time, thumb) = { let mut r = lock(&RECORDING); let o = (r.name.clone(), r.time, std::mem::take(&mut r.thumb)); r.time = local_time(); o };
    let dir = format!("{}\\{name}", settings().gallery_dir);
    let out = if !tmp.is_empty() && ensure_dir(&dir) { place(tmp, &dir, &stamp(&name, &time), next_no(&name), ".mp4") } else { None };
    if let Some(out) = out {
        log!("recorded {out} ({sec:.1} s)");
        if !err.is_empty() { warn(&format!("Recording stopped: {err}"), "Everything up to this point is saved.") }
        else if last { Toast::new(Sign::Rec, "Recording saved").sub(format!("{name}  ·  {}", length(sec))).thumb(thumb).sound(Sound::RecSaved).post() }
    } else if tmp.is_empty() { warn(if err.is_empty() { "Nothing was recorded" } else { err }, "") } else { warn("Couldn't move the recording", &format!("It is still at {tmp}")) }
    if last { STOPPING.store(false, SeqCst); send(Cmd::RecDone) }
    post(main_window(), WM_APP_REFRESH, 0, 0);
}
pub fn toggle_recording() {
    if REC.active() { return stop_recording() }
    if STOPPING.load(SeqCst) { return }
    let s = settings();
    ensure_dir(&s.gallery_dir);
    if over_limit(&s) { return warn(&format!("Not recording: the {} GB disk limit is reached", s.disk_limit_gb), "") }
    let Some(free) = free_space(&s.gallery_dir) else { return warn("Not recording: the gallery folder isn't available", "") };
    if free < 512 << 20 { return warn("Not recording: the disk is full", "") }
    restart_now();
    let name = capture_name();
    *lock(&RECORDING) = Recording { time: local_time(), name, thumb: Image::default() };
    STARTING.store(true, SeqCst);
    REC.start(&s.gallery_dir, if state().engine.get() { RING.config() } else { StreamConfig::default() });
    VIDEO.force_key.store(true, Relaxed);
    sync_engine(false); tray(NIM_MODIFY);
    log!("recording: started");
    sidebar::refresh();
}

// ---- screenshots -------------------------------------------------------------
/// `path`: the file to say it was copied for.
fn copy_image(t: &Image, path: Option<String>) { unsafe {
    let (row, head) = (t.w as usize * 4, size_of::<BITMAPINFOHEADER>());
    let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, head + row * t.h as usize) else { return };
    let p = GlobalLock(g) as *mut u8;
    if !p.is_null() {
        (p as *mut BITMAPINFOHEADER).write_unaligned(BITMAPINFOHEADER { biSize: head as u32, biWidth: t.w, biHeight: t.h, biPlanes: 1, biBitCount: 32, ..Default::default() });
        let to = std::slice::from_raw_parts_mut(p.add(head), row * t.h as usize);
        for (to, from) in to.chunks_exact_mut(row).rev().zip(t.px.chunks_exact(row)) { to.copy_from_slice(from) }
        _ = GlobalUnlock(g);
    }
    let tell = path.is_some();
    if let Some(p) = path { *lock(&COPIED) = (p, 0) }
    if !post(main_window(), WM_APP_CLIPBOARD, tell as usize, g.0 as isize) { _ = GlobalFree(Some(g)) }
} }
/// The screenshot that was copied from the overlay or viewer, and when.
static COPIED: Mutex<(String, i64)> = Mutex::new((String::new(), 0));
/// Puts a screenshot on the clipboard.
pub fn copy_screenshot(path: &str) {
    let path = path.to_string();
    std::thread::spawn(move || {
        let _com = Com::mta();
        let Some(i) = read_image(&path, i32::MAX, i32::MAX) else { return warn("Couldn't copy the screenshot", "") };
        copy_image(&i, Some(path));
    });
}
/// For a moment after it was.
pub fn copied(path: &str) -> bool { let c = lock(&COPIED); c.1 != 0 && c.0 == path }
/// That moment has passed.
pub fn copied_over() -> bool { let mut c = lock(&COPIED); let r = c.1 != 0 && now() > c.1 + 15_000_000; if r { c.1 = 0 } r }
/// Every screen in one picture.
fn grab_all(cursor: bool) -> Option<Image> {
    let all: Vec<_> = monitors().into_iter().map(|m| (m, monitor_info(m).rcMonitor)).collect();
    let (l, t) = (all.iter().map(|m| m.1.left).min()?, all.iter().map(|m| m.1.top).min()?);
    let (w, h) = (all.iter().map(|m| m.1.right).max()? - l, all.iter().map(|m| m.1.bottom).max()? - t);
    let (mut img, mut any) = (Image { w, h, px: vec![0; w as usize * h as usize * 4] }, false);
    for (m, r) in all {
        let height = r.bottom - r.top;
        let Some(p) = grab_screen(m, ShotOptions { height, aspect: (r.right - r.left) as f64 / height as f64, cursor }) else { continue };
        any = true;
        let (x, y, n) = (r.left - l, r.top - t, p.w.min(w - r.left + l) as usize * 4);
        for j in 0..p.h.min(h - y) { let (a, b) = (((y + j) as usize * w as usize + x as usize) * 4, j as usize * p.w as usize * 4); img.px[a..a + n].copy_from_slice(&p.px[b..b + n]) }
    }
    any.then_some(img)
}
pub fn save_screenshot() {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, SeqCst) { return }
    let (s, lt, name) = (settings(), local_time(), capture_name());
    let t = target();
    let one = monitor_by_index(s.shot_display).unwrap_or_else(|| unsafe { if t.game && IsWindow(Some(t.hwnd)).as_bool() && !IsIconic(t.hwnd).as_bool() { MonitorFromWindow(t.hwnd, MONITOR_DEFAULTTONEAREST) } else { t.monitor } }).0 as isize;
    JOBS.fetch_add(1, SeqCst);
    std::thread::spawn(move || {
        let (_com, t0) = (Com::mta(), now());
        // Clips and screenshots each have their own say about the overlay. When they differ, show or hide it just for this
        // picture and let the video hold its last frame meanwhile.
        let flip = s.overlay != s.shot_overlay && overlay_on_screen();
        let settle = || unsafe { _ = DwmFlush(); _ = DwmFlush() };
        if flip { VIDEO.hold.store(true, Relaxed); sleep(20); set_overlay_capture(s.shot_overlay); settle() }
        let img = if s.shot_display < 0 { grab_all(s.shot_cursor) } else { grab_screen(HMONITOR(one as _), ShotOptions { height: s.shot_height, aspect: aspect_ratio(s.shot_aspect), cursor: s.shot_cursor }) };
        if flip { set_overlay_capture(settings().overlay); settle(); VIDEO.hold.store(false, Relaxed) }
        BUSY.store(false, SeqCst);
        let grab = (now() - t0) as f64 / 1e4;
        let done = img.as_ref().ok_or("Couldn't capture the screen".to_string()).and_then(|img| {
            let dir = format!("{}\\{name}", s.gallery_dir);
            let tmp = format!("{dir}\\~shot-{}.tmp", now());
            let jpg = s.shot_format == 1;
            if over_limit(&s) { return Err(format!("Screenshot not saved: the {} GB disk limit is reached", s.disk_limit_gb)) }
            let ok = ensure_dir(&dir) && write_image(&tmp, img, jpg, s.shot_jpg_quality).is_ok();
            ok.then(|| place(&tmp, &dir, &stamp(&format!("{name} Screenshot"), &lt), lt.wMilliseconds as u32 / 10, if jpg { ".jpg" } else { ".png" })).flatten().ok_or_else(|| { _ = delete_file(&tmp); format!("Couldn't save to {dir}") })
        });
        if s.shot_clipboard && let Some(i) = &img { copy_image(i, None) }
        match (done, img) {
            (Ok(f), Some(i)) => {
                log!("screenshot {f} ({}x{}, grab {grab:.0} ms, total {:.0} ms)", i.w, i.h, (now() - t0) as f64 / 1e4);
                Toast::new(Sign::On, "Screenshot saved").sub(format!("{name}  ·  {} × {}", i.w, i.h)).thumb(shrink(&i, 320)).sound(Sound::Shot).post();
                post(main_window(), WM_APP_REFRESH, 0, 0);
            }
            (r, _) => warn(&r.err().unwrap_or_default(), ""),
        }
        JOBS.fetch_sub(1, SeqCst);
    });
}

// ---- hotkeys -----------------------------------------------------------------
fn fire(c: Cmd) { match c {
    Cmd::Save => save_clip(), Cmd::Sidebar => sidebar::toggle(), Cmd::Toggle => set_replay(!settings().replay_on), Cmd::Mic => set_mic(!settings().mic_on, true), Cmd::Record => toggle_recording(), Cmd::Shot => save_screenshot(),
    Cmd::Autostart => { set_autostart(!autostart()); sidebar::autostart_changed() }
    Cmd::RecStop => stop_recording(), Cmd::RecDone => { sync_engine(state().later.get()); tray(NIM_MODIFY); sidebar::refresh() } Cmd::Quit => unsafe { _ = DestroyWindow(main_window()) },
} }
fn fire_id(id: usize) { if let Some(c) = CMDS.get(id.wrapping_sub(1)) { fire(*c) } }
fn keys_of(s: &Settings) -> [u32; KEYS] { [s.hk_save, s.hk_sidebar, s.hk_toggle, s.hk_mic, s.hk_record, s.hk_shot] }
fn register_key(i: usize, k: u32) -> bool { unsafe { RegisterHotKey(Some(main_window()), i as i32 + 1, HOT_KEY_MODIFIERS(k >> 16) | MOD_NOREPEAT, k & 0xffff) }.is_ok() }
/// Off while a new shortcut is being typed.
pub fn hotkeys(on: bool) { unsafe {
    let (st, mut soft) = (state(), false);
    for (i, k) in keys_of(&settings()).into_iter().enumerate() {
        _ = UnregisterHotKey(Some(main_window()), i as i32 + 1);
        st.soft[i].set(0);
        if !on || k == 0 { continue }
        // Another program (NVIDIA, usually) may own the combination. Then watch the key state instead of giving up.
        if !register_key(i, k) { st.soft[i].set(k); st.soft_down[i].set(true); soft = true; log!("hotkey {} is taken by another program, watching keys instead", i + 1) }
    }
    if soft { SetTimer(Some(main_window()), 2, 20, None); } else { _ = KillTimer(Some(main_window()), 2) }
} }
pub fn modifiers(down: impl Fn(VIRTUAL_KEY) -> bool) -> u32 {
    [(down(VK_CONTROL), MOD_CONTROL), (down(VK_SHIFT), MOD_SHIFT), (down(VK_MENU), MOD_ALT), (down(VK_LWIN) || down(VK_RWIN), MOD_WIN)].into_iter().filter(|m| m.0).fold(0, |a, m| a | m.1.0)
}
fn poll_keys() {
    let dn = |v: VIRTUAL_KEY| unsafe { GetAsyncKeyState(v.0 as i32) } < 0;
    for (i, (k, down)) in state().soft.iter().zip(&state().soft_down).enumerate() {
        let k = k.get();
        if k == 0 { continue }
        if !dn(VIRTUAL_KEY(k as u16)) { down.set(false); continue }
        if !down.replace(true) && modifiers(dn) == k >> 16 { fire(CMDS[i]) }
    }
}
/// Takes a shortcut over properly once it is free.
fn reclaim_hotkeys() {
    let (mut left, mut any) = (false, false);
    for (i, k) in state().soft.iter().enumerate().filter(|k| k.1.get() != 0) {
        any = true;
        if !state().soft_down[i].get() && register_key(i, k.get()) { k.set(0); log!("hotkey {} is free again", i + 1) } else { left = true }
    }
    if any && !left { unsafe { _ = KillTimer(Some(main_window()), 2) } }
}

// ---- autostart ---------------------------------------------------------------
const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// The command Windows runs at sign-in for the copy called `name`, or nothing.
pub fn autostart_entry(name: &str) -> String {
    let mut b = [0u16; 1200];
    let mut n = size_of_val(&b) as u32;
    if unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, &w(name), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as _), Some(&mut n)) }.is_ok() { text(&b) } else { String::new() }
}
pub fn set_autostart_entry(name: &str, exe: Option<&String>) { unsafe {
    if let Some(e) = exe { let v = w(&format!("\"{e}\" --background")); _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN, &w(name), REG_SZ.0, Some(v.as_ptr() as _), (v.len() as u32 + 1) * 2) }
    else { _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, &w(name)) }
} }
pub fn autostart() -> bool { autostart_entry("simple clips").contains(&exe_path()) }
pub fn set_autostart(on: bool) { set_autostart_entry("simple clips", on.then_some(&exe_path())) }

// ---- the hidden window -------------------------------------------------------
/// Closing: complete whatever is being written first.
fn finish() { stop_recording(); for _ in 0..600 { if !SAVING.load(SeqCst) && JOBS.load(SeqCst) == 0 && !REC.active() && !STOPPING.load(SeqCst) { break } sleep(50) } }

unsafe extern "system" fn proc(h: HWND, u: u32, a: WPARAM, l: LPARAM) -> LRESULT { unsafe {
    match u {
        _ if u != 0 && u == state().taskbar.get() => tray(NIM_ADD), // Explorer restarted
        WM_HOTKEY | WM_APP_CMD => fire_id(a.0),
        WM_TIMER => match a.0 { 2 => poll_keys(), 3 => restart_now(), _ => { update_target(); note_game(); reclaim_hotkeys() } },
        WM_DISPLAYCHANGE => { VIDEO.display_gen.fetch_add(1, Relaxed); update_target() }
        WM_APP_TOAST => toast::show(Box::from_raw(l.0 as *mut Toast)),
        WM_APP_RECENTS => sidebar::on_recents(Box::from_raw(l.0 as _)),
        WM_APP_PICTURE => sidebar::on_picture(Box::from_raw(l.0 as _)),
        WM_APP_REFRESH => sidebar::recents_changed(),
        WM_APP_REDRAW => sidebar::refresh(),
        WM_APP_REOPEN => return LRESULT(sidebar::to_reopen()),
        WM_APP_CLIPBOARD => {
            let mut ok = false;
            if OpenClipboard(Some(h)).is_ok() { _ = EmptyClipboard(); ok = SetClipboardData(8 /* CF_DIB */, Some(HANDLE(l.0 as _))).is_ok(); _ = CloseClipboard() }
            if !ok { _ = GlobalFree(Some(HGLOBAL(l.0 as _))) }
            if a.0 != 0 { if ok { lock(&COPIED).1 = now(); sidebar::refresh(); preview::refresh() } else { warn("Couldn't copy the screenshot", "Another program is using the clipboard") } }
        }
        WM_APP_TRAY => match low(l.0 as usize) { NIN_SELECT => sidebar::toggle(), WM_CONTEXTMENU => { let p = mouse_at(LPARAM(a.0 as isize)); menu::open(p.0, p.1) } _ => {} },
        WM_ENDSESSION => if a.0 != 0 { finish(); stop_engine() },
        WM_DESTROY => { hotkeys(false); tray(NIM_DELETE); finish(); stop_engine(); PostQuitMessage(0) }
        _ => return DefWindowProcW(h, u, a, l),
    }
    LRESULT(0)
} }
/// Runs until the user quits.
pub fn run(class: PCWSTR, config: String, first: Option<Cmd>) { unsafe {
    *state().config.borrow_mut() = config;
    register(class, proc);
    let Ok(h) = CreateWindowExW(WS_EX_TOOLWINDOW, class, w!("simple clips"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinstance()), None) else { return log!("start: no window") };
    set_main_window(h);
    state().taskbar.set(RegisterWindowMessageW(w!("TaskbarCreated")));
    tray(NIM_ADD); hotkeys(true); update_target();
    SetTimer(Some(h), 1, 1000, None);
    use windows::Win32::UI::Accessibility::*;
    unsafe extern "system" fn front(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) { update_target() }
    let hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(front), 0, 0, WINEVENT_OUTOFCONTEXT);
    let (on, updated) = (settings().replay_on, crate::update::UPDATED.load(Relaxed));
    if on { start_engine() }
    if updated { Toast::new(if on { Sign::On } else { Sign::Off }, &format!("Updated to {}", crate::update::VERSION)).sub(format!("Instant Replay is {}", if on { "on" } else { "off" })).post() } else if on { Toast::new(Sign::On, "Instant Replay is on").post() }
    // The overlay comes back if it was open, but never on its own over a game in Fullscreen, which would minimise it.
    let reopen = updated && match crate::update::REOPEN.load(Relaxed) { -2 => !game_fullscreen(), n => n >= 0 };
    if let Some(c) = first.or(reopen.then_some(Cmd::Sidebar)) { send(c) }
    crate::update::check_soon();
    let mut m = MSG::default();
    while GetMessageW(&mut m, None, 0, 0).0 > 0 { _ = TranslateMessage(&m); DispatchMessageW(&m); }
    _ = UnhookWinEvent(hook);
    crate::encoder::wait_for_encoders();
    preview::wait();
} }
