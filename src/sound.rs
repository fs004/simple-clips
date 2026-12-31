//! Short sounds that come with some notifications. They are made here instead of loaded, and `Audio::shield` keeps them out of
//! what is being recorded.
use crate::audio::AUDIO;
use crate::common::*;
use crate::log;
use crate::settings::settings;
use std::sync::Mutex;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::core::*;

#[derive(Clone, Copy, PartialEq)]
pub enum Sound { On, Off, Saved, RecStart, RecSaved, Shot }

/// From any thread.
pub fn play(k: Sound) {
    if !settings().sounds { return }
    std::thread::spawn(move || {
        static ONE: Mutex<()> = Mutex::new(());
        let (_one, _com) = (lock(&ONE), Com::mta());
        if let Err(e) = run(&make(k)) { log!("sound: {}", Hr(&e)) }
    });
}
fn run(s: &[f32]) -> Result<()> { unsafe {
    let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let d = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
    let c: IAudioClient = d.Activate(CLSCTX_ALL, None)?;
    let f = WAVEFORMATEX { wFormatTag: 3 /* float */, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 384000, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
    c.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 10_000_000, 0, &f, None)?;
    let r: IAudioRenderClient = c.GetService()?;
    let n = (s.len() as u32).min(c.GetBufferSize()?);
    let out = std::slice::from_raw_parts_mut(r.GetBuffer(n)? as *mut f32, n as usize * 2);
    for (o, v) in out.chunks_exact_mut(2).zip(s) { o.fill(*v) }
    r.ReleaseBuffer(n, 0)?;
    if !AUDIO.shield(&take_text(d.GetId()?)) { log!("sound: left out, it would be in the recording"); return Ok(()) }
    let r = c.Start();
    if r.is_ok() { for _ in 0..100 { sleep(10); if !matches!(c.GetCurrentPadding(), Ok(1..)) { break } } sleep(30); _ = c.Stop() }
    AUDIO.unshield();
    r
} }

fn make(k: Sound) -> Vec<f32> {
    let mut s = vec![0f32; 48 * 340];
    match k {
        Sound::On => { note(&mut s, 0, 659.); note(&mut s, 80, 880.) }
        Sound::Off => { note(&mut s, 0, 880.); note(&mut s, 80, 659.) }
        Sound::Saved => { note(&mut s, 0, 1047.); note(&mut s, 70, 1568.) }
        Sound::RecStart => { note(&mut s, 0, 587.); note(&mut s, 80, 587.) }
        Sound::RecSaved => { note(&mut s, 0, 784.); note(&mut s, 80, 587.) }
        Sound::Shot => shutter(&mut s)
    }
    s
}
/// A soft ping that fades within a quarter of a second.
fn note(s: &mut [f32], ms: usize, hz: f32) {
    for (i, s) in s[ms * 48..].iter_mut().enumerate().take(48 * 250) {
        let (t, w) = (i as f32 / 48000., i as f32 / 48000. * hz * std::f32::consts::TAU);
        *s += 0.09 * (w.sin() + 0.2 * (w * 2.).sin()) * (t / 0.004).min(1.) * (-t / 0.045).exp() * ((0.25 - t) / 0.03).min(1.);
    }
}
/// A camera's shutter: it snaps open, slides, and snaps shut a little brighter.
fn shutter(s: &mut [f32]) {
    let mut seed = 0x2545f491u32;
    let mut noise = || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / 8388608. - 1. };
    // Noise ringing at `hz`, as the metal parts do: from `ms` on, fading by `fade` seconds
    let mut ring = |s: &mut [f32], ms: usize, hz: f32, narrow: f32, level: f32, fade: f32| {
        let (w, r) = (hz * std::f32::consts::TAU / 48000., narrow);
        let (mut a, mut b) = (0., 0.);
        for (i, s) in s[ms * 48..].iter_mut().enumerate().take((fade * 7. * 48000.) as usize) {
            let t = i as f32 / 48000.;
            let v = noise() * (1. - r) + 2. * r * w.cos() * a - r * r * b;
            (b, a) = (a, v);
            *s += v * level * (t / 0.0004).min(1.) * (-t / fade).exp();
        }
    };
    for (ms, k) in [(0, 1.), (9, 0.45), (58, 1.1), (66, 0.5)] {
        let up = if ms > 50 { 1.25 } else { 1. };
        ring(s, ms, 1500. * up, 0.93, 0.9 * k, 0.006);
        ring(s, ms, 3600. * up, 0.90, 0.9 * k, 0.004);
        ring(s, ms, 7200., 0.80, 0.5 * k, 0.0025);
    }
    ring(s, 14, 5200., 0.75, 0.05, 0.02);
    for ms in [0, 58] { for (i, s) in s[ms * 48..].iter_mut().enumerate().take(48 * 50) { let t = i as f32 / 48000.; *s += 0.10 * (t * 190. * std::f32::consts::TAU).sin() * (t / 0.001).min(1.) * (-t / 0.008).exp() } }
    for s in s { *s *= 0.3 } // about as loud as the others
}
