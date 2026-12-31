//! System sounds + microphone -> ring -> cleanup / gain -> mix -> AAC.
//!
//! While you play, one thread only collects: it polls both devices ten times a second and puts the samples in the ring as
//! they are. Everything that costs something (noise suppression, mix, AAC) happens in `render_audio` when a clip is saved,
//! or on the fly while a recording runs. Each source writes into a buffer indexed by absolute time, so a device that goes
//! quiet, vanishes or drifts never shifts the other one, or the video. All volume controls are plain multiplication on our
//! copy of the samples: IAudioEndpointVolume is deliberately not used anywhere in this program.
use crate::common::*;
use crate::games::{Target, target};
use crate::log;
use crate::mp4::{REC, Reader};
use crate::ring::{Packet, RING, Segment, StreamConfig};
use crate::settings::*;
use crate::video::VIDEO;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows::core::*;

const RATE: i64 = 48000;

unsafe extern "C" { // third_party/rnnoise
    fn rnnoise_create(model: *mut c_void) -> *mut c_void;
    fn rnnoise_destroy(st: *mut c_void);
    fn rnnoise_process_frame(st: *mut c_void, out: *mut f32, input: *const f32) -> f32;
}

#[derive(Clone)]
pub struct Device { pub id: String, pub name: String }
pub fn list_devices(capture: bool) -> Vec<Device> {
    let list = || -> Result<Vec<Device>> { unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let c = e.EnumAudioEndpoints(if capture { eCapture } else { eRender }, DEVICE_STATE_ACTIVE)?;
        Ok((0..c.GetCount()?).filter_map(|i| { let d = c.Item(i).ok()?; Some(Device { id: take_text(d.GetId().ok()?), name: friendly_name(&d).unwrap_or_default() }) }).collect())
    } };
    list().unwrap_or_default()
}
fn friendly_name(d: &IMMDevice) -> Result<String> { unsafe {
    let mut v = d.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?;
    let a = &v.Anonymous.Anonymous;
    let s = if a.vt == VT_LPWSTR { a.Anonymous.pwszVal.to_string().unwrap_or_default() } else { String::new() };
    _ = PropVariantClear(&mut v);
    Ok(s)
} }

/// Samples addressed by absolute index since the start.
struct Timeline { ch: usize, end: i64, b: Vec<f32> }
impl Timeline {
    const N: usize = 1 << 17;
    fn new(ch: usize) -> Self { Self { ch, end: -1, b: vec![0.; Self::N * ch] } }
    fn at(&mut self, pos: i64) -> &mut [f32] { let k = (pos as usize & (Self::N - 1)) * self.ch; &mut self.b[k..k + self.ch] }
    fn add(&mut self, pos: i64, s: &[f32]) {
        let ch = self.ch;
        if self.end >= 0 && (1..=2).contains(&(pos - self.end)) { for p in self.end..pos { self.at(p).copy_from_slice(&s[..ch]) } } // slipped a sample: no hole, that would click
        for (p, s) in (pos..).zip(s.chunks_exact(ch)) { if p >= 0 { self.at(p).copy_from_slice(s) } }
        self.end = pos + (s.len() / ch) as i64;
    }
    fn take(&mut self, pos: i64, o: &mut [f32]) { for (p, o) in (pos..).zip(o.chunks_exact_mut(self.ch)) { let s = self.at(p); o.copy_from_slice(s); s.fill(0.) } }
    fn clear(&mut self) { self.b.fill(0.); self.end = -1 }
}

struct Source { loopback: bool, /** Only this program, if not 0 */ app: u32, /** The one that can't be recorded alone */ no_app: u32, tap: Option<Tap>, /** How far the time stamps are off, smoothed */ off: f64, want: String, open_id: String, is_default: bool, en: Option<IMMDeviceEnumerator>, dev: Option<(IAudioClient, IAudioCaptureClient)>, pos: i64, retry: i64, check: i64, buf: Vec<f32> }
impl Source {
    fn new(loopback: bool) -> Self { Self { loopback, app: 0, no_app: 0, tap: None, off: 0., want: String::new(), open_id: String::new(), is_default: false, en: None, dev: None, pos: -1, retry: 0, check: 0, buf: vec![] } }
    fn close(&mut self) { if let Some((c, _)) = self.dev.take() { unsafe { _ = c.Stop() } } self.tap = None; self.pos = -1 }
    fn is_open(&self) -> bool { self.dev.is_some() || self.tap.is_some() }
    fn choose(&mut self, id: &str) { if self.want != id { self.want = id.into(); self.close(); self.retry = 0 } }
    /// 0: everything the speakers get.
    fn choose_app(&mut self, pid: u32) { let pid = if pid == self.no_app { 0 } else { pid }; if self.app != pid { self.app = pid; self.close(); self.retry = 0 } }
    fn wanted(&self) -> Option<IMMDevice> { unsafe {
        if self.want.is_empty() { return None }
        let d = self.en.as_ref()?.GetDevice(&w(&self.want)).ok()?;
        (d.GetState().ok()? == DEVICE_STATE_ACTIVE).then_some(d)
    } }
    fn default(&self) -> Result<IMMDevice> { unsafe { self.en.as_ref().ok_or(Error::from(E_POINTER))?.GetDefaultAudioEndpoint(if self.loopback { eRender } else { eCapture }, eConsole) } }
    fn id(d: &IMMDevice) -> String { unsafe { d.GetId() }.map(take_text).unwrap_or_default() }
    fn open(&mut self) -> Result<()> { unsafe {
        if self.en.is_none() { self.en = Some(CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?) }
        if self.app != 0 {
            match Tap::open(self.app, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE) {
                Ok(t) => { (self.tap, self.is_default, self.off) = (Some(t), false, 0.); self.open_id.clear(); log!("audio: only the game's sound"); return Ok(()) }
                Err(e) => { log!("audio: can't record the game alone, recording everything {}", Hr(&e)); (self.no_app, self.app) = (self.app, 0) }
            }
        }
        let chosen = self.wanted();
        self.is_default = chosen.is_none(); // chosen device unplugged: use the default until it returns
        let d = match chosen { Some(d) => d, None => self.default()? };
        self.open_id = Self::id(&d);
        let c: IAudioClient = d.Activate(CLSCTX_ALL, None)?;
        let f = WAVEFORMATEX { wFormatTag: 3 /* float */, nChannels: 2, nSamplesPerSec: RATE as u32, nAvgBytesPerSec: RATE as u32 * 8, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
        c.Initialize(AUDCLNT_SHAREMODE_SHARED, if self.loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 } | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 10_000_000, 0, &f, None)?;
        let cap = c.GetService()?;
        c.Start()?;
        self.dev = Some((c, cap));
        log!("audio: {} open", if self.loopback { "speakers" } else { "mic" });
        Ok(())
    } }
    /// Calls `sink(position, stereo samples)` for everything the device has for us. `None`: closed, and not yet time to try again.
    fn poll(&mut self, epoch: i64, mut sink: impl FnMut(i64, &[f32])) -> Option<Result<()>> {
        let t = now();
        if self.dev.is_some() && t > self.check { // follow default-device changes and reconnects
            self.check = t + 2 * HNS;
            if self.is_default && (self.wanted().is_some() || self.default().map(|d| Self::id(&d)).unwrap_or_default() != self.open_id) { self.close(); self.retry = 0 }
        }
        if !self.is_open() {
            if t < self.retry { return None }
            if let Err(e) = self.open() { self.close(); self.retry = t + 2 * HNS; return Some(Err(e)) }
        }
        let r = self.read(epoch, &mut sink);
        if r.is_err() { self.close() }
        Some(r)
    }
    fn read(&mut self, epoch: i64, sink: &mut impl FnMut(i64, &[f32])) -> Result<()> { unsafe {
        if let Some(t) = &self.tap {
            for (qpc, s) in t.take()? { // without gaps, but its stamps jump about by up to 20 ms
                let exact = (qpc - epoch) * 6 / 1250 - LATE;
                if self.pos < 0 || (exact - self.pos).abs() > RATE / 10 { self.pos = exact; self.off = 0. }
                self.off += ((exact - self.pos) as f64 - self.off) * 0.02;
                let mut skip = 0;
                if self.off > RATE as f64 / 125. { self.pos += 1 } else if self.off < RATE as f64 / -125. { skip = 1 }
                sink(self.pos, &s[(skip * 2).min(s.len())..]);
                self.pos += (s.len() / 2 - skip.min(s.len() / 2)) as i64;
            }
            return Ok(());
        }
        let Some((_, cap)) = &self.dev else { return Ok(()) };
        while cap.GetNextPacketSize()? > 0 {
            let (mut n, mut p, mut fl, mut qpc) = (0u32, std::ptr::null_mut(), 0u32, 0u64);
            cap.GetBuffer(&mut p, &mut n, &mut fl, None, Some(&mut qpc))?;
            let exact = (qpc as i64 - epoch) * 6 / 1250; // 100 ns -> samples
            let (timed, off, mut skip) = (fl & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0, (exact - self.pos).abs(), 0);
            if self.pos < 0 || (timed && off > RATE / 40) { self.pos = exact }
            else if timed && off > RATE / 500 { if exact > self.pos { self.pos += 1 } else if n > 1 { skip = 1 } } // clock drift: slip one sample per packet, inaudible
            let len = (n as usize - skip) * 2;
            self.buf.clear();
            if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() { self.buf.resize(len, 0.) } else { self.buf.extend_from_slice(std::slice::from_raw_parts((p as *const f32).add(skip * 2), len)) }
            cap.ReleaseBuffer(n)?;
            sink(self.pos, &self.buf);
            self.pos += len as i64 / 2;
        }
        Ok(())
    } }
}

/// The same sound without our own, from Windows' process loopback. It is sample for sample what `Source` gets, only stamped a little
/// later, but it covers every device and not just the chosen one. So it only runs, and stands in, while a sound of ours plays.
struct Clean { tap: Tap, since: i64, s: Vec<f32>, stamps: Vec<i64>, /** Position of the first sample */ base: i64 }
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::mpsc::Sender<()>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl { fn ActivateCompleted(&self, _: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> Result<()> { _ = self.0.send(()); Ok(()) } }
/// What a program and those it started play, or everything else. Exactly the same samples as in a recording of the speakers.
fn process_sound(pid: u32, mode: PROCESS_LOOPBACK_MODE, wake: HANDLE) -> Result<(IAudioClient, IAudioCaptureClient)> { unsafe {
    let mut a = AUDIOCLIENT_ACTIVATION_PARAMS { ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, ..Default::default() };
    a.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: mode };
    let mut v = std::mem::ManuallyDrop::new(PROPVARIANT::default()); // it points to `a`, which isn't its to free
    let i = &mut *v.Anonymous.Anonymous;
    i.vt = VT_BLOB;
    i.Anonymous.blob = BLOB { cbSize: size_of_val(&a) as u32, pBlobData: &mut a as *mut _ as *mut u8 };
    let (tx, rx) = std::sync::mpsc::channel();
    let done: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
    let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*v), &done)?;
    if rx.recv_timeout(Duration::from_millis(300)).is_err() { return Err(E_FAIL.into()) }
    let (mut hr, mut u) = (S_OK, None);
    op.GetActivateResult(&mut hr, &mut u)?;
    hr.ok()?;
    let c: IAudioClient = u.ok_or(E_POINTER)?.cast()?;
    let f = WAVEFORMATEX { wFormatTag: 3 /* float */, nChannels: 2, nSamplesPerSec: RATE as u32, nAvgBytesPerSec: RATE as u32 * 8, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
    c.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 10_000_000, 0, &f, None)?;
    c.SetEventHandle(wake)?;
    let cap = c.GetService()?;
    c.Start()?;
    Ok((c, cap))
} }
/// Fetches that sound on a thread of its own: Windows keeps only 30 ms of it, whatever size of buffer is asked for.
struct Tap { got: Arc<Mutex<Tapped>>, stop: Arc<AtomicBool>, thread: Option<JoinHandle<()>> }
#[derive(Default)]
struct Tapped { /** Time stamp and samples */ q: VecDeque<(i64, Vec<f32>)>, end: Option<Error> }
impl Tap {
    fn open(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<Self> {
        let (got, stop, (tx, rx)) = (Arc::new(Mutex::new(Tapped::default())), Arc::new(AtomicBool::new(false)), std::sync::mpsc::channel());
        let (to, end) = (got.clone(), stop.clone());
        let thread = std::thread::spawn(move || unsafe {
            name_thread("game audio");
            let _com = Com::mta();
            let Ok(wake) = CreateEventW(None, false, false, None) else { return };
            let mut task = 0;
            let boost = AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task); // a few microseconds of work, but it can't wait for a game that uses the whole processor
            match process_sound(pid, mode, wake) {
                Ok((c, cap)) => {
                    _ = tx.send(Ok(()));
                    while !end.load(Relaxed) {
                        WaitForSingleObject(wake, 100);
                        if let Err(e) = Self::fetch(&cap, &to) { lock(&to).end = Some(e); break }
                    }
                    _ = c.Stop();
                }
                Err(e) => _ = tx.send(Err(e)),
            }
            if let Ok(b) = boost { _ = AvRevertMmThreadCharacteristics(b) }
            _ = CloseHandle(wake);
        });
        let t = Self { got, stop, thread: Some(thread) };
        rx.recv().unwrap_or(Err(E_FAIL.into())).map(|_| t)
    }
    unsafe fn fetch(cap: &IAudioCaptureClient, to: &Mutex<Tapped>) -> Result<()> { unsafe {
        while cap.GetNextPacketSize()? > 0 {
            let (mut n, mut p, mut fl, mut qpc) = (0u32, std::ptr::null_mut(), 0u32, 0u64);
            cap.GetBuffer(&mut p, &mut n, &mut fl, None, Some(&mut qpc))?;
            let len = n as usize * 2;
            let s = if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() { vec![0.; len] } else { std::slice::from_raw_parts(p as *const f32, len).to_vec() };
            cap.ReleaseBuffer(n)?;
            let mut t = lock(to);
            if t.q.len() > 500 { t.q.pop_front(); } // nobody has asked for five seconds
            t.q.push_back((qpc as i64, s));
        }
        Ok(())
    } }
    fn take(&self) -> Result<VecDeque<(i64, Vec<f32>)>> { let mut t = lock(&self.got); if let Some(e) = t.end.take() { return Err(e) } Ok(std::mem::take(&mut t.q)) }
}
impl Drop for Tap { fn drop(&mut self) { self.stop.store(true, Relaxed); if let Some(t) = self.thread.take() { _ = t.join() } } }
/// How much later its sound is stamped, in samples. Give or take a few milliseconds, unless the sound itself tells.
const LATE: i64 = 750;
impl Clean {
    fn open() -> Result<Self> { Ok(Self { tap: Tap::open(unsafe { GetCurrentProcessId() }, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)?, since: now(), s: vec![], stamps: vec![], base: 0 }) }
    fn len(&self) -> i64 { self.s.len() as i64 / 2 }
    fn read(&mut self, epoch: i64) -> Result<()> { for (qpc, s) in self.tap.take()? { self.stamps.push((qpc - epoch) * 6 / 1250 - self.len()); self.s.extend(s) } Ok(()) }
    /// Finds the same moment in what `Source` got, of which everything from `from` on is still there.
    fn line_up(&mut self, ts: &mut Timeline, from: i64) {
        self.stamps.sort_unstable();
        let (n, first) = (self.len(), self.stamps.get(self.stamps.len() / 2).copied().unwrap_or(0));
        self.base = first - LATE;
        let m = n.min(2048);
        let w = &self.s[((n - m) * 2) as usize..];
        let power: f32 = w.iter().map(|v| v * v).sum();
        if power < m as f32 * 1e-9 { return } // silence
        let mut best = (f32::MAX, 0);
        for l in -2400..=960 {
            let at = first + l + n - m;
            if at < from || at + m > ts.end { continue }
            let mut e = 0.;
            for (i, w) in w.chunks_exact(2).enumerate() { let t = ts.at(at + i as i64); e += (t[0] - w[0]).powi(2) + (t[1] - w[1]).powi(2); if e >= best.0 { break } }
            if e < best.0 { best = (e, l) }
        }
        if best.0 < power * 0.5 { self.base = first + best.1 }
        if best.0 > power * 0.01 { log!("audio: another device plays too, or the sound without ours doesn't line up ({:.0} %)", (best.0 / power).min(9.99) * 100.) }
    }
    /// Stands in for the samples from `pos` on that are in `range`.
    fn patch(&self, pos: i64, o: &mut [f32], range: std::ops::Range<i64>) {
        for (p, o) in (pos..).zip(o.chunks_exact_mut(2)) {
            let i = p - self.base;
            if range.contains(&p) && i >= 0 { if i < self.len() { o.copy_from_slice(&self.s[i as usize * 2..][..2]) } else { o.fill(0.) } }
        }
    }
}
/// What `Audio::shield` and the audio thread tell each other.
#[derive(Default)]
struct Shield { state: Guard, /** Where our sound plays */ device: String, from: i64, /** 0: still playing */ until: i64 }
#[derive(Default, PartialEq, Clone, Copy)]
enum Guard { #[default] Idle, Asked, Ready, Failed }

struct Denoiser(*mut c_void);
impl Denoiser { fn new() -> Self { Self(unsafe { rnnoise_create(std::ptr::null_mut()) }) } fn run(&mut self, x: &[f32; FRAME], y: &mut [f32; FRAME]) -> f32 { unsafe { rnnoise_process_frame(self.0, y.as_mut_ptr(), x.as_ptr()) } } }
impl Drop for Denoiser { fn drop(&mut self) { unsafe { rnnoise_destroy(self.0) } } }

const FRAME: usize = 480;
const LOOK: usize = 3;
const DELAY: i64 = 960; // RNNoise latency, measured: overlap-add plus one frame of look-ahead
/// Interfaces often carry the mic on one input only; averaging in the dead channel would halve it.
struct Mono { el: f32, er: f32, wl: f32, o: Vec<f32> }
impl Mono {
    fn mix(&mut self, s: &[f32]) -> &[f32] {
        let (mut l, mut r, n) = (0., 0., (s.len() / 2).max(1) as f32);
        for s in s.chunks_exact(2) { l += s[0] * s[0]; r += s[1] * s[1] }
        self.el = self.el * 0.98 + l / n * 0.02;
        self.er = self.er * 0.98 + r / n * 0.02;
        let to = if self.el > self.er * 30. { 1. } else if self.er > self.el * 30. { 0. } else { 0.5 };
        self.o.clear();
        for s in s.chunks_exact(2) { self.wl += (to - self.wl) * 0.001; self.o.push(s[0] * self.wl + s[1] * (1. - self.wl)) }
        &self.o
    }
}

/// The settings a stretch of mic was recorded with. Kept with the samples: they apply from when you change them.
#[derive(Clone, Copy)]
struct MicSet { volume: u8, boost: u8, mode: u8, strength: u8, gate: u8 }
impl MicSet { fn of(s: &Settings) -> Self { Self { volume: s.mic_volume as u8, boost: s.mic_boost as u8, mode: s.ns_mode as u8, strength: s.ns_strength as u8, gate: s.ns_gate as u8 } } }

/// Voice isolation. Standard = RNNoise. Strong = RNNoise plus a gate driven by its voice probability, with 30 ms of
/// look-ahead so the start of a word isn't clipped.
struct MicChain { ns: Option<Denoiser>, input: Vec<f32>, pos: i64, gate: f32, hold: i32, dry: [[f32; FRAME]; 2], dry_at: usize, look: VecDeque<[f32; FRAME]>, can_ns: bool, /** Peak after processing and voice probability, 0..1 */ level: f32, voice: f32 }
/// Bends what goes over `knee` instead of cutting it off at 1.
fn soft(v: f32, knee: f32) -> f32 { let a = v.abs(); if a > knee { (knee + (1. - knee) * ((a - knee) / (1. - knee)).tanh()).copysign(v) } else { v } }
impl MicChain {
    fn new() -> Self { Self { ns: None, input: vec![], pos: 0, gate: 0., hold: 0, dry: [[0.; FRAME]; 2], dry_at: 0, look: VecDeque::new(), can_ns: unsafe { IsProcessorFeaturePresent(PF_AVX2_INSTRUCTIONS_AVAILABLE) }.as_bool(), level: 0., voice: 0. } }
    /// Calls `out(position, samples)`; positions trail the input by what the steps look ahead.
    fn push(&mut self, pos: i64, s: &[f32], set: MicSet, mut out: impl FnMut(i64, &[f32])) {
        if (pos - (self.pos + self.input.len() as i64)).abs() > FRAME as i64 { self.input.clear(); self.look.clear(); self.dry = [[0.; FRAME]; 2]; self.pos = pos }
        self.input.extend_from_slice(s);
        let gain = set.volume as f32 / 100. * 10f32.powf(set.boost as f32 / 100.);
        let mode = if self.can_ns { set.mode as i32 } else { NS_OFF };
        let input = std::mem::take(&mut self.input);
        let frames = input.chunks_exact(FRAME);
        let rest = frames.remainder().to_vec();
        for f in frames {
            let (mut p, mut o) = (self.pos, [0f32; FRAME]);
            self.pos += FRAME as i64;
            o.copy_from_slice(f);
            let mut v = 0.;
            if mode != NS_OFF {
                let (x, mut y) = (o.map(|v| v * 32768.), [0f32; FRAME]);
                v = self.ns.get_or_insert_with(Denoiser::new).run(&x, &mut y);
                let (wet, dry) = (set.strength as f32 / 100., std::mem::replace(&mut self.dry[self.dry_at], o));
                for i in 0..FRAME { o[i] = y[i] / 32768. * wet + dry[i] * (1. - wet) }
                self.dry_at ^= 1;
                p -= DELAY;
            }
            self.voice = v;
            if mode == NS_STRONG {
                if v > 0.10 + 0.85 * set.gate as f32 / 100. { self.hold = 25 } else if self.hold > 0 { self.hold -= 1 }
                self.look.push_back(o);
                if self.look.len() <= LOOK { continue }
                o = self.look.pop_front().unwrap();
                p -= (LOOK * FRAME) as i64;
                let to = if self.hold > 0 { 1. } else { 0. };
                let k = if to > self.gate { 1. / 240. } else { 1. / 4800. }; // 5 ms open, 100 ms close
                for f in &mut o { self.gate += (to - self.gate).clamp(-k, k); *f *= self.gate }
            } else { self.look.clear() }
            let mut peak = 0f32;
            for f in &mut o { *f = soft(*f * gain, 0.8); peak = peak.max(f.abs()) } // boost can't hard-clip
            self.level = peak.max(self.level * 0.85);
            out(p, &o);
        }
        self.input = rest;
    }
}

struct Aac { t: IMFTransform, fed: i64, at: VecDeque<i64>, out_size: u32, err: HRESULT }
impl Aac {
    const PRIMING: i64 = 1024; // samples of encoder delay in front of the stream
    fn new() -> Result<Self> { unsafe {
        let t: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_ALL)?;
        let kind = |sub: &GUID| -> Result<IMFMediaType> {
            let m = media_type()?;
            m.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?; m.SetGUID(&MF_MT_SUBTYPE, sub)?;
            m.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?; m.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?; m.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            Ok(m)
        };
        let (i, o) = (kind(&MFAudioFormat_PCM)?, kind(&MFAudioFormat_AAC)?);
        i.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?; i.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE as u32 * 4)?;
        o.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24000)?; o.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        t.SetInputType(0, &i, 0)?; t.SetOutputType(0, &o, 0)?;
        let out_size = t.GetOutputStreamInfo(0)?.cbSize.max(8192);
        _ = t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        Ok(Self { t, fed: 0, at: VecDeque::new(), out_size, err: S_OK })
    } }
    fn check(&mut self, r: Result<()>) { if let Err(e) = r && e.code() != self.err && e.code() != MF_E_TRANSFORM_NEED_MORE_INPUT { self.err = e.code(); log!("audio: AAC {}", Hr(&e)) } }
    /// 1024 stereo samples in; calls `out(position, bytes)` for what is ready.
    fn encode(&mut self, pos: i64, s: &[f32], out: &mut dyn FnMut(i64, &[u8])) { let r = self.feed(pos, s).and_then(|_| self.read(out)); self.check(r) }
    fn finish(&mut self, out: &mut dyn FnMut(i64, &[u8])) { unsafe { _ = self.t.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }; let r = self.read(out); self.check(r) }
    fn feed(&mut self, pos: i64, s: &[f32]) -> Result<()> { unsafe {
        let (smp, b, bytes) = (MFCreateSample()?, MFCreateMemoryBuffer(4096)?, s.len() * 2);
        let mut p = std::ptr::null_mut();
        b.Lock(&mut p, None, None)?;
        for (o, s) in std::slice::from_raw_parts_mut(p as *mut i16, s.len()).iter_mut().zip(s) { *o = (s.clamp(-1., 1.) * 32767.).round_ties_even() as i16 }
        b.Unlock()?; b.SetCurrentLength(bytes as u32)?; smp.AddBuffer(&b)?;
        smp.SetSampleTime(self.fed * 640000 / 3)?; smp.SetSampleDuration(213333)?; // the encoder refuses samples without a time
        self.fed += 1;
        self.t.ProcessInput(0, &smp, 0)?;
        self.at.push_back(pos - Self::PRIMING);
        Ok(())
    } }
    fn read(&mut self, out: &mut dyn FnMut(i64, &[u8])) -> Result<()> { unsafe { loop {
        let (os, ob) = (MFCreateSample()?, MFCreateMemoryBuffer(self.out_size)?);
        os.AddBuffer(&ob)?;
        let (mut d, mut st, mut n, mut p) = ([MFT_OUTPUT_DATA_BUFFER { pSample: std::mem::ManuallyDrop::new(Some(os)), ..Default::default() }], 0, 0, std::ptr::null_mut());
        let r = self.t.ProcessOutput(0, &mut d, &mut st);
        let [d] = d;
        drop((std::mem::ManuallyDrop::into_inner(d.pSample), std::mem::ManuallyDrop::into_inner(d.pEvents)));
        r?;
        let Some(pos) = self.at.pop_front() else { continue };
        ob.Lock(&mut p, None, Some(&mut n))?;
        out(pos, std::slice::from_raw_parts(p, n as usize));
        ob.Unlock()?;
    } } }
}

const BLOCK: usize = 1024;
/// 1024 samples of both sources, as recorded. `mic` is empty when there was nothing on it.
#[derive(Clone)]
struct Block { pos: i64, sys: Vec<f32>, mic: Vec<f32>, set: MicSet }

type Sink<'a> = &'a mut dyn FnMut(u8, i64, &[u8]); // track, position, bytes
/// The expensive half: Block -> cleanup, gain, mix -> AAC. Runs behind a recording, or over a clip being saved.
struct Render { chain: MicChain, tm: Timeline, enc: Vec<Aac>, q: VecDeque<Block>, next: i64, set: Option<MicSet>, mic: Vec<f32> }
impl Render {
    const LAG: usize = 3; // blocks a mix waits for the mic chain: 2 frames + LOOK + one unfinished
    fn new(separate: bool) -> Option<Self> {
        let enc = (0..=separate as usize).map(|_| Aac::new()).collect::<Result<_>>().map_err(|e| log!("audio: AAC encoder unavailable {}", Hr(&e))).ok()?;
        Some(Self { chain: MicChain::new(), tm: Timeline::new(1), enc, q: VecDeque::new(), next: 0, set: None, mic: vec![0.; BLOCK] })
    }
    fn feed(&mut self, b: Block, out: Sink) {
        if !self.q.is_empty() && b.pos != self.next { self.drain(out) } // sleep, or nothing to record for a while
        if !b.mic.is_empty() { self.set = Some(b.set) }
        self.voice(b.pos, &b.mic);
        self.next = b.pos + BLOCK as i64;
        self.q.push_back(b);
        while self.q.len() > Self::LAG { self.mix(out) }
    }
    fn finish(&mut self, out: Sink) { self.drain(out); for (i, e) in self.enc.iter_mut().enumerate() { e.finish(&mut |p, d| out(i as u8 + 1, p, d)) } }
    fn voice(&mut self, pos: i64, m: &[f32]) {
        let Some(set) = self.set else { return };
        let tm = &mut self.tm;
        self.chain.push(pos, if m.is_empty() { &[0.; BLOCK] } else { m }, set, |p, o| tm.add(p, o));
    }
    fn drain(&mut self, out: Sink) {
        for _ in 0..Self::LAG { self.voice(self.next, &[]); self.next += BLOCK as i64 }
        while !self.q.is_empty() { self.mix(out) }
        self.tm.clear();
    }
    fn mix(&mut self, out: Sink) {
        let Some(mut b) = self.q.pop_front() else { return };
        b.sys.resize(BLOCK * 2, 0.);
        self.tm.take(b.pos, &mut self.mic);
        let separate = self.enc.len() > 1;
        if !separate { for (s, m) in b.sys.chunks_exact_mut(2).zip(&self.mic) { for s in s { *s = soft(*s + m, 0.9) } } }
        self.enc[0].encode(b.pos, &b.sys, &mut |p, d| out(1, p, d));
        if separate {
            for (s, m) in b.sys.chunks_exact_mut(2).zip(&self.mic) { s.fill(*m) }
            self.enc[1].encode(b.pos, &b.sys, &mut |p, d| out(2, p, d));
        }
    }
}

const HEAD: usize = 12;
/// A raw packet: scale and mic settings, then 16-bit samples, or none when it is silent. Scaled to the loudest sample, so a
/// quiet mic keeps its detail and nothing over full scale is cut off. False: silent.
fn pack(o: &mut Vec<u8>, s: &[f32], m: MicSet) -> bool {
    let peak = s.iter().fold(0f32, |a, s| a.max(s.abs()));
    o.clear();
    o.extend((peak / 32767.).to_le_bytes()); o.extend([m.volume, m.boost, m.mode, m.strength, m.gate, 0, 0, 0]);
    if peak <= 1e-7 { return false }
    let k = 32767. / peak;
    o.extend(s.iter().flat_map(|s| ((s * k).round_ties_even() as i16).to_le_bytes()));
    true
}
fn unpack(p: &[u8]) -> Option<(Vec<f32>, MicSet)> {
    let (head, data) = p.split_at_checked(HEAD)?;
    let k = f32::from_le_bytes(head[..4].try_into().ok()?);
    Some((data.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]]) as f32 * k).collect(), MicSet { volume: head[4], boost: head[5], mode: head[6], strength: head[7], gate: head[8] }))
}

/// Turns the raw sound of a snapshot into what goes in the file: noise suppression, gain, mix, AAC.
pub fn render_audio(pkts: &mut Vec<Packet>, cfg: &StreamConfig, end: i64) -> bool {
    let raw: Vec<_> = pkts.extract_if(.., |p| p.track > 0).collect();
    let (Some(t0), Some(start)) = (raw.first().map(|p| p.ts), pkts.first().map(|p| p.ts)) else { return false };
    let Some(mut r) = Render::new(cfg.audio_tracks > 1) else { return false };
    let (mut mem, mut made, mut rd, mut cur) = (Vec::new(), Vec::new(), Reader::default(), None::<Block>);
    let mut out = |track: u8, pos: i64, d: &[u8]| {
        let ts = t0 + pos * 1250 / 6;
        if ts < start - 106666 || ts > end { return } // frames are 21.3 ms: begin with the one closest to the first video frame
        made.push((ts, mem.len() as u32, d.len() as u32, track));
        mem.extend_from_slice(d);
    };
    for p in &raw {
        let Some((s, set)) = rd.get(p).and_then(unpack) else { continue };
        if p.track == 2 { if let Some(b) = &mut cur { b.mic = s; b.set = set } continue } // follows the system sounds of the same moment
        let b = Block { pos: ((p.ts - t0) as f64 * 6. / 1250.).round() as i64, sys: s, mic: vec![], set };
        if let Some(b) = cur.replace(b) { r.feed(b, &mut out) }
    }
    if let Some(b) = cur { r.feed(b, &mut out) }
    r.finish(&mut out);
    let seg = Arc::new(Segment::of(mem));
    pkts.extend(made.iter().map(|&(ts, off, size, track)| Packet { ts, seg: seg.clone(), off, size, track, key: true }));
    !made.is_empty()
}

fn make_wav(s: &[f32]) -> Vec<u8> {
    let (n, r) = (s.len() as u32 * 2, RATE as u32);
    let mut v = Vec::with_capacity(44 + n as usize);
    v.extend(b"RIFF"); v.extend((36 + n).to_le_bytes()); v.extend(b"WAVEfmt "); v.extend(16u32.to_le_bytes());
    v.extend([1, 0, 1, 0]); v.extend(r.to_le_bytes()); v.extend((r * 2).to_le_bytes()); v.extend([2, 0, 16, 0]);
    v.extend(b"data"); v.extend(n.to_le_bytes());
    for s in s { v.extend(((s * 32767.) as i16).to_le_bytes()) }
    v
}

pub struct Audio {
    thread: Mutex<Option<JoinHandle<()>>>, run: AtomicBool, recording: AtomicBool, level: AtomicU32, voice: AtomicU32, hurry_until: AtomicI64, wm: Mutex<()>, wake: Condvar,
    shield: Mutex<Shield>,
    pub mic_ok: AtomicBool,
    /// Someone is looking at the level meter until then
    pub meter_until: AtomicI64,
    /// 0 idle, 1 recording, 2 playing
    pub test: AtomicI32,
}
pub static AUDIO: Audio = Audio { thread: Mutex::new(None), run: AtomicBool::new(false), recording: AtomicBool::new(false), level: AtomicU32::new(0), voice: AtomicU32::new(0), hurry_until: AtomicI64::new(0), wm: Mutex::new(()), wake: Condvar::new(), shield: Mutex::new(Shield { state: Guard::Idle, device: String::new(), from: 0, until: 0 }), mic_ok: AtomicBool::new(true), meter_until: AtomicI64::new(0), test: AtomicI32::new(0) };

impl Audio {
    /// `record` off: only runs the mic, for the level meter.
    pub fn start(&'static self, record: bool) { self.stop(); *lock(&self.shield) = Shield::default(); self.recording.store(record, Relaxed); self.run.store(true, Relaxed); *lock(&self.thread) = Some(std::thread::spawn(move || self.main(record))) }
    pub fn stop(&self) { self.nudge(|| self.run.store(false, Relaxed)); if let Some(t) = lock(&self.thread).take() { _ = t.join() } self.meter(0., 0.); self.test.store(0, Relaxed) }
    /// Something is about to be saved: hand over the sound quickly for a moment.
    pub fn hurry(&self) { self.nudge(|| self.hurry_until.store(now() + 15_000_000, Relaxed)) }
    /// A sound of ours is about to play on `device`: keep it out of the recording until `unshield`. False if that can't be done.
    pub fn shield(&self, device: &str) -> bool {
        if !self.running() || !self.recording() { return true }
        { let mut s = lock(&self.shield); s.state = Guard::Asked; s.device = device.into(); s.until = 0 }
        self.hurry();
        for _ in 0..100 {
            let mut s = lock(&self.shield);
            if !self.running() { s.state = Guard::Idle; return true }
            match s.state {
                Guard::Asked => {}
                Guard::Failed => { s.state = Guard::Idle; return false }
                _ => { if s.from == 0 { s.from = now() - 200_000 } return true } // the one before may not have been written yet
            }
            drop(s);
            sleep(5);
        }
        lock(&self.shield).state = Guard::Idle;
        false
    }
    pub fn unshield(&self) { lock(&self.shield).until = now() + 800_000 }
    /// The audio thread's side of it.
    fn guard(&self, clean: &mut Option<Clean>, sys: &Source, ts: &mut Timeline, epoch: i64, mixed: i64) {
        let mut s = lock(&self.shield);
        if s.state == Guard::Asked && clean.is_none() {
            // Recording another device, only the game, or nothing: our sound isn't in there.
            if !sys.is_open() || sys.open_id != s.device { s.state = Guard::Ready } else { match Clean::open() { Ok(c) => *clean = Some(c), Err(e) => { log!("audio: without our sounds {}", Hr(&e)); s.state = Guard::Failed } } }
        }
        if let Some(c) = clean {
            if let Err(e) = c.read(epoch) { log!("audio: without our sounds {}", Hr(&e)); if s.state == Guard::Asked { s.state = Guard::Failed } *clean = None }
            else if s.state == Guard::Asked && (c.base != 0 || c.len() >= RATE / 12 || now() - c.since > 1_500_000) { if c.base == 0 { c.line_up(ts, mixed) } s.state = Guard::Ready }
        }
        if s.state != Guard::Asked && s.until != 0 && now() > s.until + 5_000_000 { *clean = None; *s = Shield::default() }
    }
    fn nudge(&self, f: impl Fn()) { { let _l = lock(&self.wm); f() } self.wake.notify_all() }
    pub fn running(&self) -> bool { self.run.load(Relaxed) }
    pub fn recording(&self) -> bool { self.recording.load(Relaxed) }
    /// Peak after processing, 0..1
    pub fn mic_level(&self) -> f32 { f32::from_bits(self.level.load(Relaxed)) }
    /// Voice probability, 0..1
    pub fn mic_voice(&self) -> f32 { f32::from_bits(self.voice.load(Relaxed)) }
    fn meter(&self, level: f32, voice: f32) { self.level.store(level.to_bits(), Relaxed); self.voice.store(voice.to_bits(), Relaxed) }
    /// Records 5 s of the processed mic, then plays it back.
    pub fn start_mic_test(&self) { _ = self.test.compare_exchange(0, 1, Relaxed, Relaxed) }

    fn main(&self, record: bool) {
        name_thread("audio");
        let _com = Com::mta();
        let (mut sys, mut mic, mut ts, mut tm, mut mono, mut meter) = (Source::new(true), Source::new(false), Timeline::new(2), Timeline::new(1), Mono { el: 0., er: 0., wl: 0.5, o: vec![] }, MicChain::new());
        let (epoch, mut mixed, mut last_mic, mut rested) = (now(), 0i64, S_OK, false);
        let (mut test, mut wav, mut raw, mut test_end) = (Vec::<f32>::new(), Vec::new(), Vec::new(), 0);
        let (separate, mut live, mut recent) = (settings().separate_tracks, None::<Render>, VecDeque::<Block>::new());
        let mut clean = None::<Clean>;
        let mut rec = |track: u8, pos: i64, d: &[u8]| REC.on_packet(track, epoch + pos * 1250 / 6, true, d);
        while self.running() {
            let s = settings();
            let set = MicSet::of(&s);
            // Nothing is being recorded (no game, or a skipped one): close the devices too.
            let rest = record && VIDEO.idle.load(Relaxed) && !REC.active();
            let look = self.test.load(Relaxed) != 0 || now() < self.meter_until.load(Relaxed);
            if rested && !rest { ts.clear(); tm.clear() }
            rested = rest;
            if rest { if sys.is_open() { sys.close() } }
            else if record { sys.choose(&s.sys_device); let t = if s.game_sound_only { target() } else { Target::default() }; sys.choose_app(if t.game { t.pid } else { 0 }); _ = sys.poll(epoch, |p, d| ts.add(p, d)) }
            self.guard(&mut clean, &sys, &mut ts, epoch, mixed);
            if !look { meter.level = 0.; meter.voice = 0. }
            if s.mic_on && (!rest || look) {
                mic.choose(&s.mic_device);
                let testing = self.test.load(Relaxed) == 1;
                let r = mic.poll(epoch, |p, d| {
                    let m = mono.mix(d);
                    if record { tm.add(p, m) }
                    if look { meter.push(p, m, set, |_, o| if testing { test.extend_from_slice(o) }) }
                });
                if let Some(r) = r {
                    let code = r.as_ref().map_or_else(|e| e.code(), |_| S_OK);
                    if let Err(e) = &r && code != last_mic { log!("audio: mic {}", Hr(e)) }
                    last_mic = code;
                    self.mic_ok.store(r.is_ok(), Relaxed);
                }
            } else if mic.dev.is_some() { mic.close(); meter.level = 0.; meter.voice = 0. }
            self.meter(meter.level, meter.voice);
            if self.test.load(Relaxed) == 1 && test.len() as i64 >= RATE * 5 {
                wav = make_wav(&test); test.clear();
                unsafe { _ = PlaySoundW(PCWSTR(wav.as_ptr() as _), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT) };
                self.test.store(2, Relaxed); test_end = now() + 51_000_000;
            }
            if self.test.load(Relaxed) == 2 && now() > test_end { self.test.store(0, Relaxed) }

            if record && !rest {
                if !REC.active() { live = None }
                else if live.is_none() { live = Render::new(separate); if let Some(l) = &mut live { for b in &recent { l.feed(b.clone(), &mut rec) } } } // warmed up by the time the recording starts
                // Stay 150 ms behind real time so late packets have landed.
                let (ready, n) = ((now() - epoch) * 6 / 1250 - RATE * 3 / 20, BLOCK as i64);
                if ready - mixed > RATE * 2 { mixed = ready / n * n } // woke from sleep
                let vol = s.sys_volume as f32 / 100.;
                let ours = { let s = lock(&self.shield); let at = |t: i64| (t - epoch) * 6 / 1250; if s.from == 0 { 0..0 } else { at(s.from)..if s.until == 0 { i64::MAX } else { at(s.until) } } };
                while mixed + n <= ready {
                    let mut b = if recent.len() >= 47 { recent.pop_front().unwrap() } else { Block { pos: 0, sys: vec![], mic: vec![], set } };
                    b.pos = mixed; b.set = set; b.sys.resize(BLOCK * 2, 0.); b.mic.resize(BLOCK, 0.);
                    ts.take(mixed, &mut b.sys); tm.take(mixed, &mut b.mic);
                    if let Some(c) = &clean { c.patch(mixed, &mut b.sys, ours.clone()) }
                    if vol != 1. { for s in &mut b.sys { *s *= vol } }
                    let at = epoch + mixed * 1250 / 6;
                    pack(&mut raw, &b.sys, set); RING.append(1, at, true, &raw);
                    if pack(&mut raw, &b.mic, set) { RING.append(2, at, true, &raw) } else { b.mic.clear() }
                    if let Some(l) = &mut live { l.feed(b.clone(), &mut rec) }
                    recent.push_back(b);
                    mixed += n;
                }
            }
            // The devices hold a second of sound, so there is no hurry, and no need to push in front of a game.
            let l = lock(&self.wm);
            if self.running() { drop(self.wake.wait_timeout(l, Duration::from_millis(if look || now() < self.hurry_until.load(Relaxed) { 20 } else { 100 }))) }
        }
        if self.test.load(Relaxed) == 2 { unsafe { _ = PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0)) } }
        drop(wav);
        sys.close(); mic.close();
    }
}
