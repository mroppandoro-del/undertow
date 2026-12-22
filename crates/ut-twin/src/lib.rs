//! ut-twin: the "twin brain" codec.
//!
//! Both ends of a link keep an identical twin: a memory of everything already exchanged (a
//! sliding window of past bytes) and a learning predictor (adaptive probability models that keep
//! learning across every message). To send a message, the sender codes it *against* that shared
//! state: anything the other side already has becomes a short reference, and everything else is
//! coded with probabilities the predictor has learned from your past traffic. The receiver's twin
//! reverses it exactly, and both twins learn the message, so they stay identical. The more you
//! send, the less new data each message contains.
//!
//! Honest limits: it cannot shrink data that is new *and* unpredictable (already-compressed
//! video, images, archives, encrypted traffic). Such messages fall back to "stored" mode and cost
//! the message plus a few header bytes.
//!
//! Frame: `"TW" | ver u8 | method u8 | digest u64 | len varint | body`.
//! `digest` fingerprints the twin state before this message; a receiver whose twin differs
//! refuses the frame (`TwinError::OutOfSync`) instead of decoding garbage.

pub mod rc;
use rc::{Dec, Enc, Tree, PROB_INIT};

const MIN_MATCH: usize = 4;
const MAX_MATCH: usize = 1 << 16;
const HASH_BITS: u32 = 20;
const CHAIN_DEPTH: usize = 24;
/// A match this long is good enough: stop searching (speed).
const GOOD_ENOUGH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwinError { BadFrame, OutOfSync, Corrupt }

impl std::fmt::Display for TwinError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self { TwinError::BadFrame => "not a twin frame", TwinError::OutOfSync => "the two twins' memories differ", TwinError::Corrupt => "corrupt twin frame" })
    }
}
impl std::error::Error for TwinError {}

/// Adaptive models (the learning predictor). Identical on both sides.
#[derive(Clone)]
struct Model {
    is_match: [u16; 4],
    is_rep: [u16; 2],
    lit: Vec<u16>, // [prev byte][bit-tree node]
    len_slot: Tree,
    dist_slot: [Tree; 4],
    rep0: u64,
    last_match: bool,
}

impl Model {
    fn new() -> Self {
        Model { is_match: [PROB_INIT; 4], is_rep: [PROB_INIT; 2], lit: vec![PROB_INIT; 256 * 256], len_slot: Tree::new(5),
            dist_slot: [Tree::new(6), Tree::new(6), Tree::new(6), Tree::new(6)], rep0: 1, last_match: false }
    }
    fn match_ctx(&self, prev: u8) -> usize { (self.last_match as usize) * 2 + (prev >= 0x80) as usize }
}

fn bitlen(v: u64) -> u32 { 64 - v.leading_zeros() }

/// The shared memory plus the predictor. Use one `Twin` per direction on each side.
pub struct Twin {
    buf: Vec<u8>,
    base: u64,
    window: usize,
    model: Model,
    digest: u64,
    // Match finder (only the sending twin uses it; built lazily).
    head: Vec<u64>,
    chain: Vec<u32>,
    indexed_to: u64,
}

fn hash4(b: &[u8]) -> usize {
    let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
}

impl Twin {
    /// `window` = bytes of shared memory (e.g. 8 << 20). Both sides must use the same value.
    pub fn new(window: usize) -> Self {
        let window = window.next_power_of_two().max(1 << 16);
        Twin { buf: Vec::new(), base: 0, window, model: Model::new(), digest: 0xcbf2_9ce4_8422_2325, head: Vec::new(), chain: Vec::new(), indexed_to: 0 }
    }

    /// Fingerprint of the twin state (changes with every message).
    pub fn digest(&self) -> u64 { self.digest }
    /// Total bytes this twin has learned.
    pub fn learned(&self) -> u64 { self.base + self.buf.len() as u64 }

    fn end(&self) -> u64 { self.base + self.buf.len() as u64 }
    fn at(&self, abs: u64) -> u8 { self.buf[(abs - self.base) as usize] }

    fn learn(&mut self, msg: &[u8]) {
        let mut d = self.digest ^ (msg.len() as u64).wrapping_mul(0x100_0000_01b3);
        for &b in msg { d ^= b as u64; d = d.wrapping_mul(0x100_0000_01b3); }
        self.digest = d;
    }

    /// Keep memory bounded: once the buffer exceeds 2 windows, drop all but the last window.
    fn trim(&mut self) {
        if self.buf.len() > 2 * self.window {
            let drop = self.buf.len() - self.window;
            self.buf.drain(..drop);
            self.base += drop as u64;
        }
    }

    fn ensure_finder(&mut self) {
        if self.head.is_empty() {
            self.head = vec![0; 1 << HASH_BITS];
            self.chain = vec![0; self.window];
            self.indexed_to = self.base;
        }
    }

    /// Index every position up to (not including) `upto`.
    fn index_upto(&mut self, upto: u64) {
        let start = self.indexed_to.max(self.base);
        let mut p = start;
        while p < upto && p + 4 <= self.end() {
            let i = (p - self.base) as usize;
            let h = hash4(&self.buf[i..i + 4]);
            let prev = self.head[h];
            let slot = (p % self.window as u64) as usize;
            self.chain[slot] = if prev > 0 && p + 1 - prev <= self.window as u64 { (p + 1 - prev) as u32 } else { 0 };
            self.head[h] = p + 1;
            p += 1;
        }
        self.indexed_to = self.indexed_to.max(p);
    }

    fn match_len(&self, a: u64, b: u64, limit: usize) -> usize {
        let (ai, bi) = ((a - self.base) as usize, (b - self.base) as usize);
        let (x, y) = (&self.buf[ai..ai + limit], &self.buf[bi..bi + limit]);
        let mut n = 0;
        while n + 8 <= limit {
            let d = u64::from_le_bytes(x[n..n + 8].try_into().unwrap()) ^ u64::from_le_bytes(y[n..n + 8].try_into().unwrap());
            if d != 0 { return n + (d.trailing_zeros() / 8) as usize; }
            n += 8;
        }
        while n < limit && x[n] == y[n] { n += 1; }
        n
    }

    /// Longest match for position p: (length, distance).
    fn find(&self, p: u64, limit: usize) -> (usize, u64) {
        if limit < MIN_MATCH { return (0, 0); }
        let i = (p - self.base) as usize;
        let mut cand = self.head[hash4(&self.buf[i..i + 4])];
        let (mut best, mut best_d) = (0usize, 0u64);
        let lo = p.saturating_sub(self.window as u64 - 1).max(self.base);
        for _ in 0..CHAIN_DEPTH {
            if cand == 0 { break; }
            let c = cand - 1;
            if c >= p || c < lo { break; }
            let n = self.match_len(c, p, limit);
            if n > best { best = n; best_d = p - c; if n == limit || n >= GOOD_ENOUGH { break; } }
            let step = self.chain[(c % self.window as u64) as usize];
            if step == 0 { break; }
            cand = c + 1 - step as u64;
        }
        (best, best_d)
    }

    fn enc_len(m: &mut Model, e: &mut Enc, len: usize) {
        let v = (len - MIN_MATCH) as u64 + 1;
        let k = bitlen(v) - 1;
        m.len_slot.enc(e, k);
        if k > 0 { e.direct((v & ((1 << k) - 1)) as u32, k); }
    }
    fn dec_len(m: &mut Model, d: &mut Dec) -> usize {
        let k = m.len_slot.dec(d);
        let v = if k > 0 { (1u64 << k) | d.direct(k) as u64 } else { 1 };
        (v - 1) as usize + MIN_MATCH
    }
    fn enc_dist(m: &mut Model, e: &mut Enc, len: usize, dist: u64) {
        let slot = bitlen(dist);
        m.dist_slot[(len - MIN_MATCH).min(3)].enc(e, slot);
        if slot > 1 {
            let lowbits = slot - 1;
            let v = dist & ((1 << lowbits) - 1);
            if lowbits > 24 { e.direct((v >> 24) as u32, lowbits - 24); e.direct((v & 0xFF_FFFF) as u32, 24); } else { e.direct(v as u32, lowbits); }
        }
    }
    fn dec_dist(m: &mut Model, d: &mut Dec, len: usize) -> u64 {
        let slot = m.dist_slot[(len - MIN_MATCH).min(3)].dec(d);
        if slot <= 1 { return slot as u64; }
        let lowbits = slot - 1;
        let v = if lowbits > 24 { ((d.direct(lowbits - 24) as u64) << 24) | d.direct(24) as u64 } else { d.direct(lowbits) as u64 };
        (1u64 << lowbits) | v
    }

    fn enc_lit(m: &mut Model, e: &mut Enc, prev: u8, b: u8) {
        let base = prev as usize * 256;
        let mut node = 1usize;
        for i in (0..8).rev() { let bit = ((b >> i) & 1) as u32; e.bit(&mut m.lit[base + node], bit); node = (node << 1) | bit as usize; }
    }
    fn dec_lit(m: &mut Model, d: &mut Dec, prev: u8) -> u8 {
        let base = prev as usize * 256;
        let mut node = 1usize;
        for _ in 0..8 { node = (node << 1) | d.bit(&mut m.lit[base + node]) as usize; }
        (node - 256) as u8
    }

    /// Code `msg` against the shared state and learn it. Returns the frame to send.
    /// Quick check for data that is both new and random-looking (video, encrypted, archives):
    /// near-8-bit byte entropy and no long match at sampled positions. Such data is stored
    /// without the full search, but still remembered, so a later resend of it dedups.
    fn looks_new_and_random(&self, start: u64, msg: &[u8]) -> bool {
        if msg.len() < 64 * 1024 { return false; }
        let mut hist = [0u32; 256];
        let sample = &msg[..msg.len().min(256 * 1024)];
        for &b in sample { hist[b as usize] += 1; }
        let n = sample.len() as f64;
        let h: f64 = hist.iter().filter(|&&c| c > 0).map(|&c| { let p = c as f64 / n; -p * p.log2() }).sum();
        if h < 7.9 { return false; }
        let step = (msg.len() / 64).max(1);
        (0..64).all(|k| {
            let off = (k * step) as u64;
            let p = start + off;
            if p + 4 > self.end() || p < self.indexed_to.min(start) { return true; }
            let (l, _) = self.find(p, (msg.len() - off as usize).min(256));
            l < 32
        })
    }

    pub fn pack(&mut self, msg: &[u8]) -> Vec<u8> {
        let digest_before = self.digest;
        let snapshot = self.model.clone();
        self.ensure_finder();
        let start = self.end();
        self.buf.extend_from_slice(msg);
        if self.looks_new_and_random(start, msg) {
            let mut out = Vec::with_capacity(msg.len() + 24);
            out.extend_from_slice(b"TW\x01\x00");
            out.extend_from_slice(&digest_before.to_be_bytes());
            let mut n = msg.len() as u64;
            loop { let b = (n & 0x7f) as u8; n >>= 7; if n == 0 { out.push(b); break; } out.push(b | 0x80); }
            out.extend_from_slice(msg);
            self.learn(msg);
            self.index_upto(self.end());
            self.trim_with_finder();
            return out;
        }
        let mut e = Enc::new();
        let mut m = std::mem::replace(&mut self.model, Model::new());
        let end = self.end();
        let mut p = start;
        while p < end {
            self.index_upto(p);
            let limit = ((end - p) as usize).min(MAX_MATCH);
            let prev = if p > self.base { self.at(p - 1) } else { 0 };
            // Repeat-distance match (very cheap to code).
            let rep_len = if m.rep0 <= p - self.base && m.rep0 > 0 { self.match_len(p - m.rep0, p, limit) } else { 0 };
            let (mut len, mut dist) = self.find(p, limit);
            // Lazy matching: if the next position has a clearly longer match, emit a literal now.
            if len >= MIN_MATCH && len < 32 && p + 1 < end && rep_len < len {
                self.index_upto(p + 1);
                let (l2, _) = self.find(p + 1, ((end - p - 1) as usize).min(MAX_MATCH));
                if l2 > len + 1 { len = 0; dist = 0; }
            }
            let ctx = m.match_ctx(prev);
            if rep_len >= MIN_MATCH && rep_len + 2 >= len {
                e.bit(&mut m.is_match[ctx], 1);
                e.bit(&mut m.is_rep[m.last_match as usize], 1);
                Self::enc_len(&mut m, &mut e, rep_len);
                p += rep_len as u64;
                m.last_match = true;
            } else if len >= MIN_MATCH {
                e.bit(&mut m.is_match[ctx], 1);
                e.bit(&mut m.is_rep[m.last_match as usize], 0);
                Self::enc_len(&mut m, &mut e, len);
                Self::enc_dist(&mut m, &mut e, len, dist);
                m.rep0 = dist;
                p += len as u64;
                m.last_match = true;
            } else {
                e.bit(&mut m.is_match[ctx], 0);
                Self::enc_lit(&mut m, &mut e, prev, self.at(p));
                p += 1;
                m.last_match = false;
            }
        }
        let body = e.finish();
        let mut out = Vec::with_capacity(body.len() + 24);
        out.extend_from_slice(b"TW\x01");
        let stored = body.len() >= msg.len();
        out.push(if stored { 0 } else { 1 });
        out.extend_from_slice(&digest_before.to_be_bytes());
        let mut n = msg.len() as u64;
        loop { let b = (n & 0x7f) as u8; n >>= 7; if n == 0 { out.push(b); break; } out.push(b | 0x80); }
        if stored {
            // Unpredictable data: send it as is; the predictor's state is left unchanged.
            out.extend_from_slice(msg);
            self.model = snapshot;
        } else {
            out.extend_from_slice(&body);
            self.model = m;
        }
        self.learn(msg);
        self.index_upto(self.end());
        self.trim_with_finder();
        out
    }

    fn trim_with_finder(&mut self) {
        self.trim();
        if self.indexed_to < self.base { self.indexed_to = self.base; }
    }

    /// Decode a frame produced by the other side's twin and learn it.
    pub fn unpack(&mut self, frame: &[u8]) -> Result<Vec<u8>, TwinError> {
        if frame.len() < 13 || &frame[..3] != b"TW\x01" { return Err(TwinError::BadFrame); }
        let method = frame[3];
        let digest = u64::from_be_bytes(frame[4..12].try_into().unwrap());
        if digest != self.digest { return Err(TwinError::OutOfSync); }
        let (mut n, mut shift, mut i) = (0u64, 0u32, 12usize);
        loop {
            let b = *frame.get(i).ok_or(TwinError::BadFrame)?;
            i += 1;
            n |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 { break; }
            shift += 7;
            if shift > 63 { return Err(TwinError::BadFrame); }
        }
        let len = usize::try_from(n).map_err(|_| TwinError::BadFrame)?;
        if len > (1 << 31) { return Err(TwinError::BadFrame); }
        let body = &frame[i..];
        let start = self.buf.len();
        match method {
            0 => {
                if body.len() != len { return Err(TwinError::Corrupt); }
                self.buf.extend_from_slice(body);
            }
            1 => {
                let mut m = self.model.clone();
                let mut d = Dec::new(body);
                let mut produced = 0usize;
                self.buf.reserve(len);
                while produced < len {
                    let p = self.end();
                    let prev = if p > self.base { self.at(p - 1) } else { 0 };
                    let ctx = m.match_ctx(prev);
                    if d.bit(&mut m.is_match[ctx]) == 1 {
                        let rep = d.bit(&mut m.is_rep[m.last_match as usize]) == 1;
                        let l = Self::dec_len(&mut m, &mut d);
                        let dist = if rep { m.rep0 } else { Self::dec_dist(&mut m, &mut d, l) };
                        if dist == 0 || dist > p - self.base || produced + l > len { self.buf.truncate(start); return Err(TwinError::Corrupt); }
                        if !rep { m.rep0 = dist; }
                        let from = (p - dist - self.base) as usize;
                        for k in 0..l { let b = self.buf[from + k]; self.buf.push(b); }
                        produced += l;
                        m.last_match = true;
                    } else {
                        let b = Self::dec_lit(&mut m, &mut d, prev);
                        self.buf.push(b);
                        produced += 1;
                        m.last_match = false;
                    }
                    if d.overran() { self.buf.truncate(start); return Err(TwinError::Corrupt); }
                }
                self.model = m;
            }
            _ => return Err(TwinError::BadFrame),
        }
        let msg = self.buf[start..].to_vec();
        self.learn(&msg);
        if !self.head.is_empty() { self.index_upto(self.end()); }
        self.trim_with_finder();
        Ok(msg)
    }

    /// Save the twin's state (memory + predictor) so it survives restarts.
    pub fn save(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.buf.len() + 300_000);
        out.extend_from_slice(b"TWSTATE1");
        for v in [self.window as u64, self.base, self.digest, self.model.rep0, self.model.last_match as u64, self.buf.len() as u64] { out.extend_from_slice(&v.to_le_bytes()); }
        let probs = self.model.is_match.iter().chain(self.model.is_rep.iter()).chain(self.model.lit.iter()).copied()
            .chain(self.model.len_slot.probs().iter().copied())
            .chain(self.model.dist_slot.iter().flat_map(|t| t.probs().iter().copied()));
        for p in probs { out.extend_from_slice(&p.to_le_bytes()); }
        out.extend_from_slice(&self.buf);
        out
    }

    /// Restore a twin saved with [`Twin::save`].
    pub fn load(data: &[u8]) -> Result<Twin, TwinError> {
        if data.len() < 56 || &data[..8] != b"TWSTATE1" { return Err(TwinError::BadFrame); }
        let r = |i: usize| u64::from_le_bytes(data[8 + 8 * i..16 + 8 * i].try_into().unwrap());
        let (window, base, digest, rep0, last, blen) = (r(0) as usize, r(1), r(2), r(3), r(4) == 1, r(5) as usize);
        let mut t = Twin::new(window);
        if t.window != window { return Err(TwinError::Corrupt); }
        let mut pos = 56;
        let mut next = || -> Result<u16, TwinError> { let v = data.get(pos..pos + 2).ok_or(TwinError::Corrupt)?; pos += 2; Ok(u16::from_le_bytes([v[0], v[1]])) };
        for p in t.model.is_match.iter_mut() { *p = next()?; }
        for p in t.model.is_rep.iter_mut() { *p = next()?; }
        for p in t.model.lit.iter_mut() { *p = next()?; }
        for p in t.model.len_slot.probs_mut().iter_mut() { *p = next()?; }
        for tr in t.model.dist_slot.iter_mut() { for p in tr.probs_mut().iter_mut() { *p = next()?; } }
        let buf = data.get(pos..pos + blen).ok_or(TwinError::Corrupt)?;
        t.buf = buf.to_vec();
        t.base = base;
        t.digest = digest;
        t.model.rep0 = rep0;
        t.model.last_match = last;
        t.indexed_to = base;
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(seed: &mut u64) -> u64 { *seed ^= *seed << 13; *seed ^= *seed >> 7; *seed ^= *seed << 17; *seed }

    fn text(n: usize, seed: u64) -> Vec<u8> {
        let words = ["the", "twin", "memory", "packet", "fountain", "sends", "only", "what", "is", "new", "and", "link", "data", "repair", "window"];
        let mut s = seed | 1;
        let mut out = Vec::new();
        while out.len() < n { out.extend_from_slice(words[(rng(&mut s) % words.len() as u64) as usize].as_bytes()); out.push(if rng(&mut s) % 9 == 0 { b'\n' } else { b' ' }); }
        out.truncate(n);
        out
    }

    #[test]
    fn roundtrip_many_messages_stays_in_sync() {
        let (mut a, mut b) = (Twin::new(1 << 16), Twin::new(1 << 16));
        let mut s = 7u64;
        for i in 0..200 {
            let msg: Vec<u8> = match i % 4 {
                0 => text(1 + (rng(&mut s) % 5000) as usize, i),
                1 => (0..(rng(&mut s) % 3000) as usize).map(|_| rng(&mut s) as u8).collect(),
                2 => vec![b'x'; (rng(&mut s) % 4000) as usize],
                _ => text(10_000, 3), // repeats: should become tiny
            };
            let f = a.pack(&msg);
            assert_eq!(b.unpack(&f).unwrap(), msg, "message {i}");
            assert_eq!(a.digest(), b.digest());
        }
        assert!(a.learned() > (1 << 17), "window must have wrapped for this test to mean anything");
    }

    #[test]
    fn repeats_and_edits_become_tiny() {
        let (mut a, mut b) = (Twin::new(1 << 22), Twin::new(1 << 22));
        let doc = text(200_000, 42);
        let first = a.pack(&doc);
        b.unpack(&first).unwrap();
        let mut edited = doc.clone();
        edited[1000..1010].copy_from_slice(b"EDITED!!!!");
        edited.extend_from_slice(b" and a new ending");
        let second = a.pack(&edited);
        assert_eq!(b.unpack(&second).unwrap(), edited);
        assert!(second.len() * 200 < edited.len(), "edited resend: {} bytes for {}", second.len(), edited.len());
    }

    #[test]
    fn random_data_costs_only_a_header() {
        let (mut a, mut b) = (Twin::new(1 << 20), Twin::new(1 << 20));
        let mut s = 99u64;
        let msg: Vec<u8> = (0..50_000).map(|_| rng(&mut s) as u8).collect();
        let f = a.pack(&msg);
        assert!(f.len() <= msg.len() + 20);
        assert_eq!(b.unpack(&f).unwrap(), msg);
    }

    #[test]
    fn random_data_sent_again_dedups() {
        let (mut a, mut b) = (Twin::new(1 << 22), Twin::new(1 << 22));
        let mut s = 5u64;
        let video: Vec<u8> = (0..1_000_000).map(|_| rng(&mut s) as u8).collect();
        let f1 = a.pack(&video);
        assert!(f1.len() >= video.len(), "new random data cannot shrink");
        assert_eq!(b.unpack(&f1).unwrap(), video);
        let f2 = a.pack(&video);
        assert!(f2.len() < 2_000, "the second send should be a few references, got {}", f2.len());
        assert_eq!(b.unpack(&f2).unwrap(), video);
    }

    #[test]
    fn out_of_sync_is_refused_not_garbled() {
        let (mut a, mut b) = (Twin::new(1 << 16), Twin::new(1 << 16));
        let f1 = a.pack(b"hello hello hello");
        let f2 = a.pack(b"hello again hello");
        assert_eq!(b.unpack(&f2), Err(TwinError::OutOfSync)); // missed f1
        b.unpack(&f1).unwrap();
        b.unpack(&f2).unwrap();
        let mut bad = a.pack(&text(5000, 1));
        let n = bad.len();
        bad[n - 10] ^= 0xff;
        let _ = b.unpack(&bad); // must not panic
    }

    #[test]
    fn save_and_load_keep_twins_identical() {
        let (mut a, mut b) = (Twin::new(1 << 18), Twin::new(1 << 18));
        for i in 0..20 { let f = a.pack(&text(20_000, i)); b.unpack(&f).unwrap(); }
        let mut a2 = Twin::load(&a.save()).unwrap();
        let mut b2 = Twin::load(&b.save()).unwrap();
        let msg = text(30_000, 5);
        let f = a2.pack(&msg);
        assert_eq!(b2.unpack(&f).unwrap(), msg);
        assert_eq!(f, a.pack(&msg), "a loaded twin must code exactly like the original");
    }
}
