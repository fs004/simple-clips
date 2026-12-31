//! Turns what the encoders produce into what an MP4 file wants.

struct Bits<'a> { p: &'a [u8], pos: usize }
impl Bits<'_> {
    fn get(&mut self, n: u32) -> u32 { (0..n).fold(0, |v, _| { let b = self.p.get(self.pos / 8).map_or(0, |b| b >> (7 - self.pos % 8) & 1); self.pos += 1; v << 1 | b as u32 }) }
    fn flag(&mut self) -> bool { self.get(1) == 1 }
}
/// A little-endian base 128 number and its length.
fn leb(p: &[u8]) -> Option<(usize, usize)> { let mut v = 0; for (i, b) in p.iter().take(8).enumerate() { v |= ((b & 127) as usize) << (7 * i); if b & 128 == 0 { return Some((v, i + 1)) } } None }

/// Removes temporal delimiters (not allowed in MP4) and pulls out the sequence header.
pub fn clean_av1(mut p: &[u8], out: &mut Vec<u8>, mut seq: Option<&mut Vec<u8>>) {
    out.clear();
    while let Some(&b) = p.first() {
        let mut h = 1 + (b >> 2 & 1) as usize;
        let mut size = p.len().saturating_sub(h);
        if b & 2 != 0 { let Some((v, k)) = p.get(h..).and_then(leb) else { return }; size = v; h += k }
        let (unit, rest) = p.split_at(h.saturating_add(size).min(p.len()));
        let kind = b >> 3 & 15;
        if kind == 1 && let Some(s) = &mut seq { **s = unit.to_vec() }
        if kind != 2 && kind != 15 { out.extend_from_slice(unit) }
        p = rest;
    }
}
pub fn make_av1c(obu: &[u8]) -> Vec<u8> {
    if obu.len() < 4 { return vec![] }
    let mut h = 1 + (obu[0] >> 2 & 1) as usize;
    if obu[0] & 2 != 0 { h += leb(&obu[h..]).map_or(0, |v| v.1) }
    let mut b = Bits { p: &obu[h..], pos: 0 };
    let (profile, mut tier) = (b.get(3), 0);
    b.get(1);
    let level = if b.flag() { b.get(5) } else {
        if b.flag() {
            b.get(32); b.get(32);
            if b.flag() { let mut z = 0; while !b.flag() && z < 32 { z += 1 } b.get(z); }
            if b.flag() { b.get(5); b.get(32); b.get(10); }
        }
        b.get(1); b.get(5); b.get(12);
        let l = b.get(5);
        if l > 7 { tier = b.get(1) }
        l
    };
    let mut r = vec![0x81, (profile << 5 | level) as u8, (tier << 7 | 0x0c) as u8, 0];
    r.extend_from_slice(obu);
    r
}

/// Parameter sets: VPS, SPS, PPS.
pub type Sets = [Vec<u8>; 3];
/// Annex B -> 4-byte length prefixed, collecting parameter sets on the way.
pub fn clean_nal(p: &[u8], hevc: bool, out: &mut Vec<u8>, mut sets: Option<&mut Sets>) {
    out.clear();
    let next = |i: usize| p[i..].windows(3).position(|w| w == [0, 0, 1]).map_or(p.len(), |k| i + k);
    let mut s = next(0);
    while s < p.len() {
        let e = next(s + 3);
        let n = &p[s + 3..e];
        let n = &n[..n.iter().rposition(|b| *b != 0).map_or(0, |k| k + 1)];
        s = e;
        let Some(&b) = n.first() else { continue };
        let (slot, skip) = if hevc { let t = b >> 1 & 63; ((32..=34).contains(&t).then(|| t as usize - 32), t == 35) } else { match b & 31 { 7 => (Some(1), false), 8 => (Some(2), false), t => (None, t == 9) } };
        if let Some(k) = slot { if let Some(s) = &mut sets { s[k] = n.to_vec() } }
        else if !skip { out.extend((n.len() as u32).to_be_bytes()); out.extend_from_slice(n) }
    }
}
fn sized(r: &mut Vec<u8>, s: &[u8]) { r.extend((s.len() as u16).to_be_bytes()); r.extend_from_slice(s) }
pub fn make_avcc([_, s, q]: &Sets) -> Vec<u8> {
    if s.len() < 4 || q.is_empty() { return vec![] }
    let mut r = vec![1, s[1], s[2], s[3], 0xff, 0xe1];
    sized(&mut r, s); r.push(1); sized(&mut r, q);
    if s[1] >= 100 { r.extend([0xfd, 0xf8, 0xf8, 0]) }
    r
}
pub fn make_hvcc(sets: &Sets) -> Vec<u8> {
    if sets[0].is_empty() || sets[1].len() < 16 || sets[2].is_empty() { return vec![] }
    let (mut s, mut z) = (Vec::with_capacity(20), 0);
    for &b in &sets[1] { if s.len() == 20 { break } if z >= 2 && b == 3 { z = 0; continue } z = if b != 0 { 0 } else { z + 1 }; s.push(b) }
    if s.len() < 15 { return vec![] }
    let mut r = vec![1];
    r.extend_from_slice(&s[3..15]);
    let (sub, nest) = ((s[2] >> 1 & 7) + 1, s[2] & 1);
    r.extend([0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, sub << 3 | nest << 2 | 3, 3]);
    for (i, p) in sets.iter().enumerate() { r.extend([0x80 | (32 + i as u8), 0, 1]); sized(&mut r, p) }
    r
}
