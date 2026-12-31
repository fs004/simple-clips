//! Minimal MP4 muxer: one video track (AV1 / HEVC / H.264) plus AAC tracks.
//! Clips are written with the index first; recordings stream to disk and get theirs at the end.
use crate::app;
use crate::audio::AUDIO;
use crate::common::*;
use crate::ring::*;
use crate::settings::AV1;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;

#[derive(Default)]
struct Boxes(Vec<u8>);
impl Boxes {
    fn u8(&mut self, v: u8) { self.0.push(v) }
    fn u16(&mut self, v: u16) { self.raw(&v.to_be_bytes()) }
    fn u32(&mut self, v: u32) { self.raw(&v.to_be_bytes()) }
    fn u64(&mut self, v: u64) { self.raw(&v.to_be_bytes()) }
    fn zero(&mut self, n: usize) { self.0.resize(self.0.len() + n, 0) }
    fn str(&mut self, s: &str) { self.raw(s.as_bytes()) }
    fn raw(&mut self, v: &[u8]) { self.0.extend_from_slice(v) }
    fn put(&mut self, at: usize, v: usize) { self.0[at..at + 4].copy_from_slice(&(v as u32).to_be_bytes()) }
    /// A box: its length is filled in once `f` has written what goes inside.
    fn open(&mut self, t: &str, f: impl FnOnce(&mut Self)) { let p = self.0.len(); self.u32(0); self.str(t); f(self); let n = self.0.len() - p; self.put(p, n) }
    fn full(&mut self, t: &str, flags: u32, f: impl FnOnce(&mut Self)) { self.open(t, |o| { o.u32(flags); f(o) }) }
    fn matrix(&mut self) { for v in [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] { self.u32(v) } }
}

#[derive(Clone)]
struct Chunk { first: u32, count: u32, off: u64 }
#[derive(Clone, Default)]
struct Track { size: Vec<u32>, key: Vec<bool>, dur: Vec<u32>, chunks: Vec<Chunk>, scale: u32, total: u64 }
impl Track {
    fn close(&mut self, d: i64) { let d = d.max(1) as u32; self.dur.push(d); self.total += d as u64 }
}
fn scale_of(track: usize) -> u32 { if track > 0 { 48000 } else { 90000 } }
fn units(dt: i64, scale: u32) -> i64 { (dt as f64 * scale as f64 / 1e7).round() as i64 }

fn write_track(o: &mut Boxes, t: &Track, id: usize, c: &StreamConfig, base: u64, now: u32, movie: u32) {
    let video = id == 1;
    let (cw, ch) = (c.width as u32, c.height as u32);
    o.open("trak", |o| {
        o.full("tkhd", if video || id == 2 { 3 } else { 1 }, |o| {
            for v in [now, now, id as u32, 0, movie] { o.u32(v) }
            o.zero(8); o.u16(0); o.u16(!video as u16); o.u16(if video { 0 } else { 0x100 }); o.u16(0); o.matrix();
            o.u32(if video { cw << 16 } else { 0 }); o.u32(if video { ch << 16 } else { 0 });
        });
        o.open("mdia", |o| {
            o.full("mdhd", 1 << 24, |o| { o.u64(now as u64); o.u64(now as u64); o.u32(t.scale); o.u64(t.total); o.u16(0x55c4); o.u16(0) });
            o.full("hdlr", 0, |o| {
                o.u32(0); o.str(if video { "vide" } else { "soun" }); o.zero(12);
                o.str(if video { "Video" } else if c.audio_tracks == 1 { "Audio" } else if id == 2 { "System sounds" } else { "Microphone" }); o.u8(0);
            });
            o.open("minf", |o| {
                if video { o.full("vmhd", 1, |o| o.zero(8)) } else { o.full("smhd", 0, |o| o.zero(4)) }
                o.open("dinf", |o| o.full("dref", 0, |o| { o.u32(1); o.full("url ", 1, |_| ()) }));
                o.open("stbl", |o| write_table(o, t, id, c, base));
            });
        });
    });
}
fn write_table(o: &mut Boxes, t: &Track, id: usize, c: &StreamConfig, base: u64) {
    let video = id == 1;
    o.full("stsd", 0, |o| {
        o.u32(1);
        if video {
            let k = c.codec as usize;
            o.open(["av01", "hvc1", "avc1"][k], |o| {
                o.zero(6); o.u16(1); o.zero(16); o.u16(c.width as u16); o.u16(c.height as u16);
                for v in [0x480000, 0x480000, 0] { o.u32(v) }
                o.u16(1); o.zero(32); o.u16(24); o.u16(0xffff);
                o.open(["av1C", "hvcC", "avcC"][k], |o| o.raw(&c.private));
                o.open("colr", |o| { o.str("nclx"); for _ in 0..3 { o.u16(1) } o.u8(0) });
                o.open("pasp", |o| { o.u32(1); o.u32(1) });
            });
        } else {
            o.open("mp4a", |o| {
                o.zero(6); o.u16(1); o.zero(8); o.u16(2); o.u16(16); o.u32(0); o.u32(48000 << 16);
                o.full("esds", 0, |o| {
                    o.raw(&[3, 25]); o.u16(id as u16); o.raw(&[0, 4, 17, 0x40, 0x15, 0]); o.u16(0x1800); o.u32(192000); o.u32(192000);
                    o.raw(&[5, 2, 0x11, 0x90, 6, 1, 2]); // AAC-LC, 48 kHz, stereo
                });
            });
        }
    });
    let mut runs: Vec<(u32, u32)> = vec![];
    for &d in &t.dur { match runs.last_mut() { Some(r) if r.1 == d => r.0 += 1, _ => runs.push((1, d)) } }
    o.full("stts", 0, |o| { o.u32(runs.len() as u32); for r in &runs { o.u32(r.0); o.u32(r.1) } });
    if video {
        let keys: Vec<u32> = (1..).zip(&t.key).filter(|k| *k.1).map(|k| k.0).collect();
        o.full("stss", 0, |o| { o.u32(keys.len() as u32); for k in &keys { o.u32(*k) } });
    }
    o.full("stsc", 0, |o| {
        let (at, mut n, mut last) = (o.0.len(), 0, 0);
        o.u32(0);
        for (i, k) in t.chunks.iter().enumerate() { if k.count != last { last = k.count; o.u32(i as u32 + 1); o.u32(last); o.u32(1); n += 1 } }
        o.put(at, n);
    });
    o.full("stsz", 0, |o| { o.u32(0); o.u32(t.size.len() as u32); for s in &t.size { o.u32(*s) } });
    o.full("co64", 0, |o| { o.u32(t.chunks.len() as u32); for k in &t.chunks { o.u64(base + k.off) } });
}
fn write_ftyp(o: &mut Boxes, c: &StreamConfig) { o.open("ftyp", |o| { o.str("mp42"); o.u32(0); o.str("isommp42"); if c.codec == AV1 { o.str("av01") } }) }
fn write_moov(o: &mut Boxes, tracks: &[Track], c: &StreamConfig, base: u64) {
    let ft = unsafe { GetSystemTimeAsFileTime() };
    let now = (((ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64) / HNS as u64 - 9561628800) as u32; // 1601 -> 1904
    let dur = (tracks[0].total * 1000).div_ceil(tracks[0].scale as u64) as u32;
    o.open("moov", |o| {
        o.full("mvhd", 0, |o| { for v in [now, now, 1000, dur, 0x10000] { o.u32(v) } o.u16(0x100); o.zero(10); o.matrix(); o.zero(24); o.u32(tracks.len() as u32 + 1) });
        for (i, t) in tracks.iter().enumerate() { write_track(o, t, i + 1, c, base, now, dur) }
    });
}

/// Reads packets back from the ring files, keeping the two most recent segments in RAM.
#[derive(Default)]
/// Reads packets back from the ring files, keeping the two most recent segments in memory.
pub struct Reader { have: [Option<(Arc<Segment>, Vec<u8>)>; 2], next: usize }
impl Reader {
    pub fn get<'a>(&'a mut self, p: &'a Packet) -> Option<&'a [u8]> {
        let r = p.off as usize..(p.off + p.size) as usize;
        if !p.seg.mem.is_empty() { return p.seg.mem.get(r) }
        let hit = self.have.iter().position(|h| h.as_ref().is_some_and(|h| Arc::ptr_eq(&h.0, &p.seg) && r.end <= h.1.len()));
        let i = match hit { Some(i) => i, None => { let i = self.next; self.next ^= 1; self.have[i] = None; self.have[i] = Some((p.seg.clone(), p.seg.read()?)); i } };
        self.have[i].as_ref()?.1.get(r)
    }
}

pub fn write_mp4(path: &str, pkts: &[Packet], cfg: &StreamConfig) -> Result<(), String> {
    let mut src: Vec<Vec<&Packet>> = vec![vec![]; 1 + cfg.audio_tracks];
    for p in pkts { if let Some(t) = src.get_mut(p.track as usize) { t.push(p) } }
    let start = src[0].first().ok_or("Nothing recorded yet")?.ts;
    while src.last().is_some_and(|t| t.is_empty()) { src.pop(); }

    let mut tracks: Vec<Track> = src.iter().enumerate().map(|(i, p)| {
        let mut t = Track { scale: scale_of(i), size: p.iter().map(|p| p.size).collect(), key: p.iter().map(|p| p.key).collect(), ..Default::default() };
        let at = |ts| units(ts - p[0].ts, t.scale);
        let mut d: Vec<i64> = p.windows(2).map(|k| at(k[1].ts) - at(k[0].ts)).collect();
        if !p.is_empty() { d.push(if i > 0 { 1024 } else { (t.scale as i32 / cfg.fps) as i64 }) }
        for d in d { t.close(d) }
        t
    }).collect();
    // Interleave in half-second chunks.
    let (mut pos, mut order, mut off, mut limit) = (vec![0; src.len()], Vec::with_capacity(pkts.len()), 0u64, start + HNS / 2);
    while pos.iter().zip(&src).any(|(k, p)| *k < p.len()) {
        for (i, p) in src.iter().enumerate() {
            let n = p[pos[i]..].iter().take_while(|p| p.ts < limit).count();
            if n == 0 { continue }
            tracks[i].chunks.push(Chunk { first: pos[i] as u32, count: n as u32, off });
            for p in &p[pos[i]..pos[i] + n] { off += p.size as u64; order.push(*p) }
            pos[i] += n;
        }
        limit += HNS / 2;
    }
    let header = |base| { let mut o = Boxes::default(); write_ftyp(&mut o, cfg); write_moov(&mut o, &tracks, cfg, base); o.u32(1); o.str("mdat"); o.u64(off + 16); o.0 };
    let mut out = header(header(0).len() as u64);

    let f = unsafe { CreateFileW(&w(path), GENERIC_WRITE.0, FILE_SHARE_MODE(0), None, CREATE_ALWAYS, FILE_FLAG_SEQUENTIAL_SCAN, None) }.map(File).map_err(|_| format!("Can't write to {}", dir_of(path)))?;
    let mut rd = Reader::default();
    out.reserve(5 << 20);
    let mut ok = true;
    for p in order {
        let Some(d) = rd.get(p) else { ok = false; break };
        out.extend_from_slice(d);
        if out.len() >= 4 << 20 { ok = f.write(&out); out.clear(); if !ok { break } }
    }
    ok = ok && f.write(&out);
    if ok { return Ok(()) }
    let full = unsafe { GetLastError() } == ERROR_DISK_FULL;
    drop(f);
    _ = delete_file(path);
    Err(if full { "The disk is full" } else { "Couldn't write the clip" }.into())
}

// ---- recording -------------------------------------------------------------
/// One file being recorded. The caller's threads only copy bytes; a private thread does all disk work.
struct RecFile { m: Mutex<Rec>, work: Condvar, cfg: StreamConfig, path: String }
#[derive(Default)]
struct Pending { data: Vec<u8>, first_ts: i64, last_ts: i64, count: u32 }
struct Rec {
    queue: VecDeque<Vec<u8>>, tracks: Vec<Track>, pend: Vec<Pending>, out: Vec<u8>, off: u64, start: i64, chunk_at: i64,
    err: String, failed: bool, /** Set when it is over; true if nothing follows */ ended: Option<bool>,
}
impl RecFile {
    fn open(path: String, cfg: StreamConfig) -> Arc<Self> {
        let n = 1 + cfg.audio_tracks;
        let m = Rec { queue: VecDeque::new(), tracks: (0..n).map(|i| Track { scale: scale_of(i), ..Default::default() }).collect(), pend: (0..n).map(|_| Pending::default()).collect(), out: vec![], off: 0, start: 0, chunk_at: 0, err: String::new(), failed: false, ended: None };
        let f = Arc::new(Self { m: Mutex::new(m), work: Condvar::new(), cfg, path });
        let g = f.clone();
        std::thread::spawn(move || g.run());
        f
    }
    fn add(&self, track: usize, ts: i64, key: bool, p: &[u8]) {
        let r = &mut *lock(&self.m);
        if r.failed || r.ended.is_some() || track >= r.tracks.len() { return }
        if track == 0 { if r.tracks[0].size.is_empty() { r.start = ts; r.chunk_at = ts } }
        else if r.tracks[0].size.is_empty() || ts < r.start - 106666 { return } // audio joins at the first video frame
        let (t, n) = (&mut r.tracks[track], &mut r.pend[track]);
        if t.size.is_empty() { n.first_ts = ts } else { t.close(units(ts - n.first_ts, t.scale) - units(n.last_ts - n.first_ts, t.scale)) }
        t.size.push(p.len() as u32); t.key.push(key);
        n.last_ts = ts; n.count += 1; n.data.extend_from_slice(p);
        if track == 0 && ts - r.chunk_at >= HNS / 2 { r.chunk_at = ts; self.chunks(r) }
    }
    fn end(&self, last: bool) { let r = &mut *lock(&self.m); if r.ended.is_none() { self.chunks(r); self.push(r); r.ended = Some(last); self.work.notify_one() } }
    fn chunks(&self, r: &mut Rec) {
        for (t, n) in r.tracks.iter_mut().zip(&mut r.pend).filter(|x| x.1.count > 0) {
            t.chunks.push(Chunk { first: t.size.len() as u32 - n.count, count: n.count, off: r.off });
            r.off += n.data.len() as u64;
            r.out.append(&mut n.data);
            n.count = 0;
        }
        if r.out.len() >= 1 << 20 { self.push(r) }
    }
    fn push(&self, r: &mut Rec) {
        if r.out.is_empty() { return }
        r.queue.push_back(std::mem::take(&mut r.out));
        self.work.notify_one();
        if r.queue.len() > 400 { Self::fail(r, "The disk is too slow") }
    }
    fn fail(r: &mut Rec, why: &str) { if !r.failed { r.failed = true; r.err = why.into(); app::send(app::Cmd::RecStop) } }

    fn run(&self) {
        name_thread("record");
        let mut head = Boxes::default();
        write_ftyp(&mut head, &self.cfg);
        let base = head.0.len() as u64 + 16;
        head.u32(1); head.str("mdat"); head.u64(0);
        let f = unsafe { CreateFileW(&w(&self.path), GENERIC_WRITE.0, FILE_SHARE_READ, None, CREATE_ALWAYS, FILE_FLAG_SEQUENTIAL_SCAN, None) }.ok().map(File);
        let put = |b: &[u8]| f.as_ref().is_some_and(|f| f.write(b));
        if put(&head.0) { app::recording_began() } else { Self::fail(&mut lock(&self.m), "Can't write to the gallery folder") }
        let (mut bytes, mut bad, mut n) = (0u64, false, 0u32);
        let (mut tracks, mut err, last) = loop {
            let b = {
                let mut r = self.work.wait_while(lock(&self.m), |r| r.ended.is_none() && r.queue.is_empty()).unwrap_or_else(|e| e.into_inner());
                match r.queue.pop_front() { Some(b) => b, None => break (std::mem::take(&mut r.tracks), r.err.clone(), r.ended.unwrap_or(true)) }
            };
            let room = n % 16 != 0 || free_space(dir_of(&self.path)).is_none_or(|f| f > 256 << 20); // leave room for the index
            n += 1;
            if bad { continue }
            if put(&b) { bytes += b.len() as u64 } else { bad = true }
            if bad || !room { Self::fail(&mut lock(&self.m), "The disk is full") }
        };
        // Index only what really reached the disk.
        for (i, t) in tracks.iter_mut().enumerate().filter(|t| !t.1.size.is_empty()) {
            t.close(if i > 0 { 1024 } else { (t.scale as i32 / self.cfg.fps) as i64 });
            let mut keep = 0;
            while let Some(c) = t.chunks.last() {
                let r = c.first as usize..(c.first + c.count) as usize;
                if c.off + t.size[r.clone()].iter().map(|s| *s as u64).sum::<u64>() <= bytes { keep = r.end; break }
                t.chunks.pop();
            }
            t.size.truncate(keep); t.key.truncate(keep); t.dur.truncate(keep);
            t.total = t.dur.iter().map(|d| *d as u64).sum();
        }
        while tracks.len() > 1 && tracks.last().is_some_and(|t| t.size.is_empty()) { tracks.pop(); }
        let (empty, mut sec, mut ok) = (tracks[0].size.is_empty(), 0., false);
        if !empty && let Some(f) = &f {
            sec = tracks[0].total as f64 / tracks[0].scale as f64;
            let at = |p: u64| unsafe { SetFilePointerEx(f.0, p as i64, None, FILE_BEGIN) }.is_ok();
            let mut m = Boxes::default();
            write_moov(&mut m, &tracks, &self.cfg, base);
            ok = at(base + bytes) && unsafe { SetEndOfFile(f.0) }.is_ok() && f.write(&m.0) && at(base - 8) && f.write(&(bytes + 16).to_be_bytes());
        }
        drop(f);
        if !ok {
            if err.is_empty() { err = if empty { "Nothing was recorded" } else { "Couldn't finish the recording" }.into() }
            if empty { _ = delete_file(&self.path) }
        }
        app::recording_file(if ok { &self.path } else { "" }, sec, &err, last);
    }
}

/// Writes everything the encoders produce to an MP4 until told to stop. Runs next to the replay ring, off the same
/// encoder, so recording and replaying at once costs nothing extra.
pub struct Recorder { m: Mutex<Inner>, active: AtomicBool, started: AtomicI64 }
struct Inner { stop_at: i64, audio_ts: i64, last_video: i64, cfg: StreamConfig, dir: String, cur: Option<Arc<RecFile>>, no: u32 }
pub static REC: Recorder = Recorder {
    m: Mutex::new(Inner { stop_at: i64::MAX, audio_ts: 0, last_video: 0, cfg: StreamConfig { codec: 0, width: 0, height: 0, fps: 60, audio_tracks: 1, private: Vec::new() }, dir: String::new(), cur: None, no: 0 }),
    active: AtomicBool::new(false), started: AtomicI64::new(0),
};
impl Inner {
    fn end_file(&mut self, last: bool) {
        if let Some(f) = self.cur.take() { f.end(last) } else if last { std::thread::spawn(|| app::recording_file("", 0., "Nothing was recorded", true)); }
    }
}
impl Recorder {
    pub fn active(&self) -> bool { self.active.load(Relaxed) }
    pub fn started_at(&self) -> i64 { self.started.load(Relaxed) }
    pub fn start(&self, dir: &str, cfg: StreamConfig) {
        let mut i = lock(&self.m);
        if self.active() { return }
        i.dir = dir.into(); i.cfg = cfg; i.cur = None; i.stop_at = i64::MAX; i.audio_ts = 0;
        self.started.store(now(), Relaxed); self.active.store(true, Relaxed);
    }
    /// Returns at once; `app::recording_file` hears about it when the file is complete.
    pub fn stop(&'static self) {
        { let mut i = lock(&self.m); if !self.active() || i.stop_at != i64::MAX { return } i.stop_at = now() }
        AUDIO.hurry();
        std::thread::spawn(|| { // sound trails the picture by ~300 ms, let it catch up
            for n in 0..50 { sleep(20); let i = lock(&self.m); if i.audio_ts >= i.stop_at - 300000 && n > 5 { break } }
            let mut i = lock(&self.m);
            self.active.store(false, Relaxed);
            i.end_file(true);
        });
    }
    pub fn on_config(&self, c: &StreamConfig) { lock(&self.m).cfg = c.clone() }
    pub fn on_private(&self, v: &[u8]) {
        let mut i = lock(&self.m);
        i.cfg.private = v.to_vec();
        if self.active() && i.cur.as_ref().is_some_and(|f| f.cfg != i.cfg) { i.end_file(false) }
    }
    pub fn on_packet(&self, track: u8, ts: i64, key: bool, p: &[u8]) {
        let mut i = lock(&self.m);
        if !self.active() { return }
        if track > 0 { i.audio_ts = i.audio_ts.max(ts) }
        if ts > i.stop_at { return }
        if i.cur.is_some() && track == 0 && ts - i.last_video > 10 * HNS { i.end_file(false) } // the PC slept: no hour-long frozen frame
        if i.cur.is_none() {
            if track > 0 || !key || i.cfg.private.is_empty() { return }
            ensure_dir(&i.dir);
            let path = format!("{}\\~recording-{}-{}.tmp", i.dir, std::process::id(), i.no);
            i.no += 1;
            i.cur = Some(RecFile::open(path, i.cfg.clone()));
        }
        if track == 0 { i.last_video = ts }
        if let Some(f) = &i.cur { f.add(track as usize, ts, key, p) }
    }
}
