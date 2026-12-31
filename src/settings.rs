//! Settings: a plain key=value file next to the exe.
use crate::common::*;
use crate::log;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;

pub const AV1: i32 = 0;
pub const HEVC: i32 = 1;
pub const H264: i32 = 2;
pub const Q_HIGH: i32 = 2;
pub const Q_CUSTOM: i32 = 3;
pub const NS_OFF: i32 = 0;
pub const NS_STANDARD: i32 = 1;
pub const NS_STRONG: i32 = 2;

trait Field { fn get(&self) -> String; fn set(&mut self, s: &str); }
impl Field for String { fn get(&self) -> String { self.clone() } fn set(&mut self, s: &str) { *self = s.into() } }
impl Field for bool { fn get(&self) -> String { (*self as i32).to_string() } fn set(&mut self, s: &str) { *self = s == "1" } }
impl Field for i32 { fn get(&self) -> String { self.to_string() } fn set(&mut self, s: &str) { *self = number(s).clamp(i32::MIN as i64, i32::MAX as i64) as i32 } }
impl Field for u32 { fn get(&self) -> String { self.to_string() } fn set(&mut self, s: &str) { *self = number(s).clamp(0, u32::MAX as i64) as u32 } }
/// The number a text starts with, 0 if none.
pub fn number(s: &str) -> i64 { let s = s.trim_start(); let n = s.char_indices().take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && *c == '-')).count(); s[..n].parse().unwrap_or(0) }

macro_rules! settings { ($($(#[$m:meta])* $name:ident: $t:ty = $def:expr, $key:literal;)*) => {
    #[derive(Clone, PartialEq)]
    pub struct Settings { $($(#[$m])* pub $name: $t,)* }
    impl Default for Settings { fn default() -> Self { Self { $($name: $def,)* } } }
    impl Settings { fn fields(&mut self) -> Vec<(&'static str, &mut dyn Field)> { vec![$(($key, &mut self.$name as &mut dyn Field),)*] } }
} }
const fn ctrl_shift(k: u8) -> u32 { (MOD_CONTROL.0 | MOD_SHIFT.0) << 16 | k as u32 }
/// The Videos folder, wherever it has been moved to.
fn videos() -> String { unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DONT_VERIFY, None) }.map(take_text).unwrap_or_else(|_| format!("{}\\Videos", std::env::var("USERPROFILE").unwrap_or_default())) }
/// Windows' own temp folder: always there, on this PC only, and what a crash leaves behind gets cleaned up.
pub fn windows_temp() -> String { let mut t = [0u16; 261]; unsafe { GetTempPathW(Some(&mut t)) }; format!("{}simple clips", text(&t)) }
settings! {
    replay_on: bool = true, "replay_on";
    desktop_capture: bool = false, "desktop_capture";
    /// "A|B": not clipped while desktop capture is off
    skip_games: String = String::new(), "skip_games";
    length_sec: i32 = 60, "length_sec";
    quality: i32 = Q_HIGH, "quality";
    /// 0 = same as the screen
    height: i32 = 1080, "height";
    fps: i32 = 60, "fps";
    codec: i32 = AV1, "codec";
    /// Mbps
    bitrate: i32 = 12, "bitrate_mbps";
    cursor: bool = true, "cursor";
    /// 0 = follow the game, n = display n
    display: i32 = 0, "display";
    /// Which `aspect_ratio()`; 0 keeps the shape and adds bars
    aspect: i32 = 1, "stretch";
    /// 0 PNG, 1 JPG
    shot_format: i32 = 0, "shot_format";
    shot_jpg_quality: i32 = 92, "shot_jpg_quality";
    shot_height: i32 = 0, "shot_height";
    shot_aspect: i32 = 1, "shot_stretch";
    /// 0 = follow the game, n = display n, -1 = all screens in one image
    shot_display: i32 = 0, "shot_display";
    shot_cursor: bool = false, "shot_cursor";
    shot_clipboard: bool = false, "shot_clipboard";
    /// The overlay and notifications show up in clips and recordings, and in screen shares: Windows hides a window from every
    /// capture or from none
    overlay: bool = true, "show_overlay";
    shot_overlay: bool = false, "shot_show_overlay";
    preview_volume: i32 = 100, "preview_volume";
    /// Slide the overlay and notifications in and out
    animations: bool = false, "animations";
    /// Record what the game plays instead of everything the speakers get
    game_sound_only: bool = false, "game_sound_only";
    /// Short sounds with the notifications about something that worked
    sounds: bool = true, "sounds";
    /// Ask GitHub for a newer version, at the start and when the overlay opens
    auto_update: bool = true, "check_for_updates";
    /// 0xrrggbb
    accent: u32 = 0xffb020, "accent_color";
    /// Empty = Windows default
    sys_device: String = String::new(), "speaker_device";
    sys_volume: i32 = 100, "speaker_volume";
    mic_on: bool = true, "mic_on";
    mic_device: String = String::new(), "mic_device";
    /// Software gain only; Windows' mic level is never touched
    mic_volume: i32 = 100, "mic_volume";
    /// 0..100 % -> 0..+20 dB
    mic_boost: i32 = 0, "mic_boost";
    ns_mode: i32 = NS_STANDARD, "ns_mode";
    ns_strength: i32 = 100, "ns_strength";
    /// Voice gate sensitivity for NS_STRONG
    ns_gate: i32 = 50, "ns_gate";
    separate_tracks: bool = false, "separate_tracks";
    disk_limit_on: bool = false, "disk_limit_on";
    disk_limit_gb: i32 = 200, "disk_limit_gb";
    temp_dir: String = windows_temp(), "temp_dir";
    gallery_dir: String = format!("{}\\simple clips", videos()), "gallery_dir";
    hk_save: u32 = ctrl_shift(b'S'), "hk_save";
    hk_sidebar: u32 = ctrl_shift(b'Z'), "hk_sidebar";
    hk_toggle: u32 = ctrl_shift(b'T'), "hk_toggle";
    hk_mic: u32 = 0, "hk_mic";
    hk_record: u32 = ctrl_shift(b'R'), "hk_record";
    hk_shot: u32 = MOD_ALT.0 << 16 | VK_F1.0 as u32, "hk_screenshot";
}

impl Settings {
    pub fn load(path: &str) -> Self {
        let mut s = Self::default();
        let Ok(raw) = std::fs::read(path) else { return s };
        let t = String::from_utf8_lossy(&raw);
        let kv: HashMap<&str, &str> = t.lines().filter_map(|l| l.trim_end_matches('\r').split_once('=')).collect();
        for (k, f) in s.fields() { if let Some(v) = kv.get(k) { f.set(v) } }
        if kv.get("share_show_overlay") == Some(&"1") { s.overlay = true } // was a setting of its own once
        s.accent &= 0xffffff;
        s.length_sec = s.length_sec.clamp(15, 1200);
        s.fps = s.fps.clamp(24, 240);
        s.bitrate = s.bitrate.clamp(1, 150);
        for h in [&mut s.height, &mut s.shot_height] { if *h != 0 { *h = (*h).clamp(360, 4320) } }
        for v in [&mut s.codec, &mut s.ns_mode] { *v = (*v).clamp(0, 2) }
        for v in [&mut s.sys_volume, &mut s.mic_volume, &mut s.mic_boost, &mut s.ns_strength, &mut s.ns_gate, &mut s.preview_volume] { *v = (*v).clamp(0, 100) }
        for v in [&mut s.aspect, &mut s.shot_aspect] { *v = (*v).clamp(0, 4) }
        s.quality = s.quality.clamp(0, 3);
        s.shot_format = s.shot_format.clamp(0, 1);
        s.shot_jpg_quality = s.shot_jpg_quality.clamp(1, 100);
        s.shot_display = s.shot_display.max(-1);
        s.disk_limit_gb = s.disk_limit_gb.clamp(1, 100000);
        if s.gallery_dir.is_empty() { s.gallery_dir = Self::default().gallery_dir }
        if s.temp_dir.is_empty() { s.temp_dir = Self::default().temp_dir }
        s
    }
    /// Loads the settings and writes down the ones that aren't in the file yet, so that a later version with other defaults doesn't
    /// change them. `before`: the program an update replaced, if there is one.
    pub fn settle(path: &str, before: &str) -> Self {
        let mut s = Self::load(path);
        let had = std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned());
        let (file, was) = (had.is_ok(), crate::update::file_version(before));
        let older = |v| was.as_ref().is_some_and(|w| crate::update::newer(v, w));
        let had = had.unwrap_or_default();
        let has = |k: &str| had.lines().any(|l| l.split_once('=').is_some_and(|(n, _)| n == k));
        // Until 1.0.3 there was no file before the first change, and these two were the other way round.
        if !file && older("1.0.3") { (s.desktop_capture, s.overlay) = (true, false) }
        if !has("hk_screenshot") && (file || older("1.0.5")) { s.hk_shot = MOD_ALT.0 << 16 | VK_F2.0 as u32 }
        if s.clone().fields().iter().any(|(k, _)| !has(k)) && !s.save(path) { log!("settings: can't write {path}") }
        s
    }
    pub fn save(&self, path: &str) -> bool {
        let mut c = self.clone();
        let o: String = c.fields().into_iter().map(|(k, f)| format!("{k}={}\r\n", f.get())).collect();
        let tmp = format!("{path}.tmp");
        std::fs::write(&tmp, o).is_ok() && unsafe { MoveFileExW(&w(&tmp), &w(path), MOVEFILE_REPLACE_EXISTING) }.is_ok()
    }
    pub fn preset_bitrate(&self) -> i32 {
        const BASE: [f64; 3] = [5., 8., 12.]; // 1080p60
        let Some(base) = BASE.get(self.quality as usize) else { return self.bitrate };
        let h = if self.height != 0 { self.height } else { 1440 } as f64;
        ((base * (h / 1080.).powf(1.5) * (self.fps as f64 / 60.).powf(0.6)).round() as i32).clamp(1, 50)
    }
}
/// Width / height for a stretch choice; 0 means "keep the shape".
pub fn aspect_ratio(i: i32) -> f64 { [0., 16. / 9., 16. / 10., 64. / 27., 4. / 3.].get(i as usize).copied().unwrap_or(0.) }

/// What everything is set to at first.
pub fn defaults() -> &'static Settings { static D: LazyLock<Settings> = LazyLock::new(Settings::default); &D }

static CURRENT: LazyLock<RwLock<Arc<Settings>>> = LazyLock::new(Default::default);
/// The settings as they are now. Cheap: threads that look many times a second share one copy.
pub fn settings() -> Arc<Settings> { CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone() }
pub fn set_settings(s: Settings) { crate::gfx::set_accent(s.accent); *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(s) }
