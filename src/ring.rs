//! The replay buffer.
//!
//! Encoded packets go to 32 MB files in the temp folder, written 1 MB at a time by one background thread, so a sleepy hard
//! drive never blocks capture and the replay length costs disk rather than RAM. The files are delete-on-close: even a crash
//! or a kill leaves nothing behind.
use crate::common::*;
use crate::log;
use crate::mp4::REC;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::*;
use windows::Win32::System::Threading::*;

#[derive(Clone, Default, PartialEq)]
pub struct StreamConfig { pub codec: i32, pub width: i32, pub height: i32, pub fps: i32, pub audio_tracks: usize, /** av1C / hvcC / avcC payload */ pub private: Vec<u8> }

#[derive(Default)]
pub struct Segment { file: Mutex<Option<File>>, bad: AtomicBool, /** Or it never was a file */ pub mem: Vec<u8> }
impl Segment {
    pub fn of(mem: Vec<u8>) -> Self { Self { mem, ..Default::default() } }
    /// Everything written to it so far.
    pub fn read(&self) -> Option<Vec<u8>> {
        let file = lock(&self.file);
        let (f, mut n, mut r) = (file.as_ref()?, 0i64, 0u32);
        unsafe {
            GetFileSizeEx(f.0, &mut n).ok()?;
            let mut d = vec![0u8; n as usize];
            ReadFile(f.0, Some(&mut d), Some(&mut r), Some(&mut OVERLAPPED::default())).ok()?;
            d.truncate(r as usize);
            Some(d)
        }
    }
}

#[derive(Clone)]
pub struct Packet { pub ts: i64, pub seg: Arc<Segment>, pub off: u32, pub size: u32, /** 0 = video, 1.. = audio; in the ring 1 = system sounds, 2 = microphone, both raw */ pub track: u8, pub key: bool }

const SEGMENT: u64 = 32 << 20;
const CHUNK: usize = 1 << 20;

#[derive(Default)]
struct Chunk { seg: Option<Arc<Segment>>, off: u64, data: Vec<u8>, seq: u64 }
impl Chunk { fn at(seg: Arc<Segment>, off: u64) -> Self { Self { seg: Some(seg), off, data: Vec::with_capacity(CHUNK + (256 << 10)), seq: 0 } } fn end(&self) -> u64 { self.off + self.data.len() as u64 } }

struct Inner { run: bool, buffering: bool, dir: String, cfg: StreamConfig, pkts: VecDeque<Packet>, queue: VecDeque<Chunk>, /** Picture, sound: in separate files, so either can be read without the other */ cur: [Chunk; 2], queued: u64, written: u64 }
impl Inner {
    fn clear(&mut self) { self.pkts.clear(); self.queue.clear(); self.cur = Default::default(); self.written = self.queued }
}
pub struct Ring { m: Mutex<Inner>, work: Condvar, done: Condvar, length: AtomicI32, thread: Mutex<Option<JoinHandle<()>>> }
pub static RING: Ring = Ring::new();

impl Ring {
    const fn new() -> Self {
        let cfg = StreamConfig { codec: 0, width: 0, height: 0, fps: 60, audio_tracks: 1, private: Vec::new() };
        let cur = [const { Chunk { seg: None, off: 0, data: Vec::new(), seq: 0 } }; 2];
        let m = Inner { run: false, buffering: true, dir: String::new(), cfg, pkts: VecDeque::new(), queue: VecDeque::new(), cur, queued: 0, written: 0 };
        Self { m: Mutex::new(m), work: Condvar::new(), done: Condvar::new(), length: AtomicI32::new(60), thread: Mutex::new(None) }
    }
    pub fn start(&'static self, dir: &str, buffering: bool) {
        self.stop();
        let mut i = lock(&self.m);
        i.dir = dir.into(); i.run = true; i.buffering = buffering;
        i.cfg = StreamConfig { fps: 60, audio_tracks: 1, ..Default::default() };
        *lock(&self.thread) = Some(std::thread::spawn(|| self.writer()));
    }
    pub fn stop(&self) {
        { let mut i = lock(&self.m); if !i.run { return } i.run = false; i.clear(); }
        self.work.notify_all(); self.done.notify_all();
        if let Some(t) = lock(&self.thread).take() { _ = t.join() }
    }
    /// Off: packets only reach the recorder.
    pub fn set_buffering(&self, on: bool) { let mut i = lock(&self.m); if i.buffering != on { i.buffering = on; i.clear(); self.done.notify_all() } }
    pub fn set_length(&self, sec: i32) { self.length.store(sec, Relaxed) }
    pub fn config(&self) -> StreamConfig { lock(&self.m).cfg.clone() }
    /// A new stream: drops everything buffered.
    pub fn reset(&self, c: StreamConfig) { REC.on_config(&c); let mut i = lock(&self.m); i.clear(); i.cfg = c; self.done.notify_all() }
    pub fn set_private(&self, v: Vec<u8>) { REC.on_private(&v); lock(&self.m).cfg.private = v }

    fn flush(&self, i: &mut Inner, k: usize) {
        if i.cur[k].data.is_empty() { return }
        let seg = i.cur[k].seg.clone().unwrap();
        let mut full = std::mem::replace(&mut i.cur[k], Chunk::at(seg, 0));
        i.cur[k].off = full.end();
        i.queued += 1;
        full.seq = i.queued;
        i.queue.push_back(full);
        self.work.notify_one();
    }
    pub fn append(&self, track: u8, ts: i64, key: bool, p: &[u8]) {
        if p.is_empty() { return }
        if track == 0 && REC.active() { REC.on_packet(track, ts, key, p) } // its sound comes from the audio thread
        let i = &mut *lock(&self.m);
        if !i.run || !i.buffering || (i.pkts.is_empty() && track == 0 && !key) { return } // video must open on a keyframe
        if i.queue.len() > 400 { // disk gone or hopelessly slow: stay bounded
            if track == 0 { log!("ring: disk is not keeping up, restarting the buffer") }
            return i.clear();
        }
        let k = (track != 0) as usize;
        if i.cur[k].seg.as_ref().is_none_or(|s| i.cur[k].end() + p.len() as u64 > SEGMENT || s.bad.load(Relaxed)) {
            self.flush(i, k);
            i.cur[k] = Chunk::at(Arc::default(), 0);
        }
        let seg = i.cur[k].seg.clone().unwrap();
        i.pkts.push_back(Packet { ts, seg, off: i.cur[k].end() as u32, size: p.len() as u32, track, key });
        i.cur[k].data.extend_from_slice(p);
        if i.cur[k].data.len() >= CHUNK { self.flush(i, k) }
        let cut = ts - (self.length.load(Relaxed) as i64 + 5) * HNS; // slack so a clip can start on a keyframe
        while i.pkts.front().is_some_and(|p| p.ts < cut) { i.pkts.pop_front(); }
    }

    fn writer(&self) {
        name_thread("disk");
        unsafe { _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        let (mut fell_back, mut no) = (false, 0);
        loop {
            let (c, mut dir) = {
                let mut i = self.work.wait_while(lock(&self.m), |i| i.run && i.queue.is_empty()).unwrap_or_else(|e| e.into_inner());
                if !i.run { return }
                (i.queue.pop_front().unwrap(), i.dir.clone())
            };
            let seg = c.seg.as_ref().unwrap();
            for attempt in 0..2 {
                if seg.bad.load(Relaxed) { break }
                let mut file = lock(&seg.file);
                if file.is_none() {
                    ensure_dir(&dir);
                    let f = format!("{dir}\\clip-{}-{no}.tmp", std::process::id());
                    no += 1;
                    if let Ok(h) = unsafe { CreateFileW(&w(&f), GENERIC_READ.0 | GENERIC_WRITE.0 | DELETE.0, FILE_SHARE_READ | FILE_SHARE_DELETE, None, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL | FILE_FLAG_DELETE_ON_CLOSE, None) } { *file = Some(File(h)) }
                }
                let mut o = OVERLAPPED::default();
                o.Anonymous.Anonymous.Offset = c.off as u32;
                let mut n = 0;
                if let Some(f) = &*file && unsafe { WriteFile(f.0, Some(&c.data), Some(&mut n), Some(&mut o)) }.is_ok() && n as usize == c.data.len() { break }
                log!("ring: write to {dir} failed ({})", unsafe { GetLastError().0 });
                if !fell_back { // keep recording on the system drive instead
                    dir = crate::settings::windows_temp();
                    fell_back = true;
                    lock(&self.m).dir = dir.clone();
                    crate::app::warn(&format!("Temp folder isn't writable. Buffering in {dir}"), "");
                }
                if c.off != 0 || attempt > 0 { seg.bad.store(true, Relaxed); break }
                *file = None; // nothing in it yet: try again in the new place
            }
            { let mut i = lock(&self.m); i.written = i.written.max(c.seq) }
            self.done.notify_all();
        }
    }

    pub fn last_video(&self) -> i64 { lock(&self.m).pkts.iter().rev().find(|p| p.track == 0).map_or(0, |p| p.ts) }

    /// Packets covering `sec` seconds up to `end`, starting on a keyframe, flushed to disk. The sound is raw and reaches a little
    /// further on both sides: `render_audio` needs the run-up.
    pub fn snapshot(&self, end: i64, sec: i32) -> Option<(Vec<Packet>, StreamConfig)> {
        let mut i = lock(&self.m);
        if !i.run || i.cfg.private.is_empty() { return None }
        // Begins at the last key frame that makes it long enough. There is one every second, so a minute is 60.0 to 60.98 s.
        let last = i.pkts.iter().rev().find(|p| p.track == 0 && p.ts <= end)?.ts + HNS / i.cfg.fps.max(1) as i64;
        let (want, mut start) = (last - sec as i64 * HNS + 2000, None);
        for p in i.pkts.iter().filter(|p| p.track == 0 && p.key && !p.seg.bad.load(Relaxed)) { if start.is_none() || p.ts <= want { start = Some(p.ts) } else { break } }
        let start = start?;
        let cfg = i.cfg.clone();
        // Sound: a second to get the noise suppression going, and at the end what it looks ahead.
        let (sound, picture) = (start - HNS..=end + HNS / 10, start..=end);
        let out: Vec<_> = i.pkts.iter().filter(|p| !p.seg.bad.load(Relaxed) && if p.track > 0 { &sound } else { &picture }.contains(&p.ts)).cloned().collect();
        self.flush(&mut i, 0); self.flush(&mut i, 1);
        let target = i.queued;
        let (i, t) = self.done.wait_timeout_while(i, Duration::from_secs(30), |i| i.written < target && i.run).unwrap_or_else(|e| e.into_inner());
        (!t.timed_out() && i.run && !out.is_empty() && out.iter().all(|p| !p.seg.bad.load(Relaxed))).then_some((out, cfg))
    }
}
