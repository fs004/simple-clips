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
        Sound::Shot => { click(&mut s, 0, 0.30); click(&mut s, 75, 0.20) }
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
/// Half of a camera's shutter: a short burst of dulled noise.
fn click(s: &mut [f32], ms: usize, level: f32) {
    let (mut seed, mut low) = (0x2545f491u32, 0.);
    for (i, s) in s[ms * 48..].iter_mut().enumerate().take(48 * 60) {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        low += ((seed >> 8) as f32 / 8388608. - 1. - low) * 0.35;
        let t = i as f32 / 48000.;
        *s += level * low * (t / 0.001).min(1.) * (-t / 0.009).exp();
    }
}
