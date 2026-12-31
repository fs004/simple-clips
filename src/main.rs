//! simple clips - instant replay from the tray.
#![windows_subsystem = "windows"]
#![allow(clippy::too_many_arguments)]
mod app;
mod audio;
mod bitstream;
mod common;
mod encoder;
mod games;
mod gfx;
mod gpu;
mod image;
mod menu;
mod mp4;
mod preview;
mod ring;
mod settings;
mod setup;
mod sidebar;
mod sound;
mod toast;
mod update;
mod video;
mod wgc;

use app::Cmd;
use common::*;
use windows::Win32::Foundation::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

fn main() { unsafe {
    std::panic::set_hook(Box::new(|p| log!("crash: {p}")));
    let mut args = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned());
    let (mut cmd, mut background, mut own, mut config) = (None, false, false, format!("{}\\settings.ini", app_dir()));
    let mut plan = setup::Plan::default();
    while let Some(a) = args.next() { match a.as_str() {
        "--save" => cmd = Some(Cmd::Save), "--overlay" | "--sidebar" => cmd = Some(Cmd::Sidebar), "--toggle" => cmd = Some(Cmd::Toggle), "--mic" => cmd = Some(Cmd::Mic), "--record" => cmd = Some(Cmd::Record), "--screenshot" => cmd = Some(Cmd::Shot), "--quit" => cmd = Some(Cmd::Quit),
        "--background" => background = true, "--visible-to-capture" => app::set_testing(true), "--no-focus" => app::set_testing(false),
        "--config" => if let Some(c) = args.next() { config = c; own = true },
        "--name-of" => if let Some(p) = args.next() {
            settings::set_settings(settings::Settings::load(&config));
            let (n, game) = games::folder_name(&p, HWND::default());
            return log!("name-of {p} -> \"{n}\" profile=\"{}\" game={}", games::profile_name(&p), game as i32);
        },
        "--uninstall" => plan.remove = true, "--quiet" => plan.quiet = true, "--updated" => update::UPDATED.store(true, std::sync::atomic::Ordering::Relaxed),
        "--reopen" => if let Some(n) = args.next().and_then(|n| n.parse().ok()) { update::REOPEN.store(n, std::sync::atomic::Ordering::Relaxed) },
        "--dir" => plan.dir = args.next().unwrap_or_default(), "--name" => plan.name = args.next().unwrap_or_default(),
        "--after" => if let Some(p) = args.next().and_then(|p| p.parse().ok()) { setup::wait_for(p, 120_000); }, // the copy that started this one
        _ => {}
    } }
    if plan.remove || setup::is_setup() { let _com = Com::sta(); std::process::exit(setup::run(plan)) }
    // A copy started with its own --config is separate from the normal one.
    let class = if own { w!("simpleclips.main.own") } else { w!("simpleclips.main") };
    let _only = CreateMutexW(None, false, if own { w!("Local\\simpleclips.own") } else { w!("Local\\simpleclips.instant-replay") });
    if GetLastError() == ERROR_ALREADY_EXISTS { // second launch drives the running copy
        for _ in 0..20 {
            let Ok(h) = FindWindowW(class, None) else { sleep(100); continue };
            if cmd.is_some() || !background { _ = AllowSetForegroundWindow(gfx::window_pid(h)); post(h, WM_APP_CMD, cmd.unwrap_or(Cmd::Sidebar) as usize, 0); }
            break;
        }
        return;
    }
    if cmd == Some(Cmd::Quit) { return }
    let set = settings::Settings::settle(&config, &update::old_exe());
    _ = delete_file(&update::old_exe()); // left behind by an update, or when build.ps1 replaced a running copy
    let _com = Com::sta();
    _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    let pt = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, StateMask: 0 };
    _ = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, &pt as *const _ as _, size_of_val(&pt) as u32);
    // Ask for a higher GPU scheduling class; Windows may refuse without admin rights, which is fine.
    if let Some(f) = LoadLibraryW(w!("gdi32.dll")).ok().and_then(|d| GetProcAddress(d, s!("D3DKMTSetProcessSchedulingPriorityClass"))) {
        let f: unsafe extern "system" fn(HANDLE, i32) -> i32 = std::mem::transmute(f);
        let mut r = f(GetCurrentProcess(), 4);
        if r != 0 { r = f(GetCurrentProcess(), 3) }
        log!("start: gpu class 0x{r:08x}");
    }
    settings::set_settings(set);
    app::run(class, config, cmd);
    _ = MFShutdown();
} }
