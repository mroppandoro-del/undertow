//! Patches between two versions of a file, made for programs as much as for text.
//!
//! When a program is rebuilt, code moves a little and every address that points across the move
//! changes by the same small amount. Exact matching sees thousands of tiny fragments; this
//! matcher follows old and new side by side *through* such differences and keeps only the
//! byte-wise difference, which is nearly all zeros plus the same few numbers again and again
//! (the idea behind bsdiff). A range coder that learns those numbers then makes them almost
//! free. Finding matches uses a seed table instead of bsdiff's suffix sort, so making a patch
//! takes seconds and a few hundred MB even for a 200 MB program; applying one is a single pass.

pub mod archive;
mod sha;
pub use sha::sha256;

use ut_twin::rc::{Dec, Enc, Tree, PROB_INIT};
use ut_twin::Twin;

const SEED: usize = 12;
const WAYS: usize = 4;
/// Following an alignment goes on while this many of the last `WINDOW` bytes agreed.
const WINDOW: usize = 32;
const KEEP: u32 = 16;
/// Largest file handled (positions are 32-bit).
pub const MAX_LEN: usize = 1 << 31;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Copy { at: usize, len: usize, from: usize }

struct Seeds { table: Vec<[u32; WAYS]>, shift: u32 }

fn hash(b: &[u8], shift: u32) -> usize {
    let a = u64::from_le_bytes(b[..8].try_into().unwrap());
    let c = u32::from_le_bytes(b[8..12].try_into().unwrap()) as u64;
    ((a.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ c.wrapping_mul(0xC2B2_AE3D_27D4_EB4F)).wrapping_mul(0x1656_67B1_9E37_79F9) >> shift) as usize
}

impl Seeds {
    fn new(old: &[u8]) -> Seeds {
        let bits = ((old.len() / 8).max(1024) as u64).next_power_of_two().trailing_zeros().clamp(10, 24);
        let shift = 64 - bits;
        let mut table = vec![[u32::MAX; WAYS]; 1 << bits];
        let mut p = 0;
        while p + SEED <= old.len() {
            let b = &mut table[hash(&old[p..], shift)];
            b.rotate_right(1);
            b[0] = p as u32;
            p += 3;
        }
        Seeds { table, shift }
    }

    /// The best old position for new data at `i`: exact for a seed, then judged by how well the
    /// following bytes agree. `near` is where the last copy would have continued.
    fn find(&self, old: &[u8], new: &[u8], i: usize, near: usize) -> Option<usize> {
        if i + SEED > new.len() { return None; }
        let mut best = (0usize, 0usize);
        for &c in &self.table[hash(&new[i..], self.shift)] {
            let c = c as usize;
            if c >= old.len() || old.get(c..c + SEED) != Some(&new[i..i + SEED]) { continue; }
            let agree = old[c..].iter().zip(&new[i..]).take(256).filter(|(a, b)| a == b).count();
            let score = agree * 4 + if c.abs_diff(near) < 1 << 16 { 24 } else { 0 };
            if score > best.0 { best = (score, c); }
        }
        // A bare seed in the middle of nothing costs more to describe than it saves.
        (best.0 >= 20 * 4).then_some(best.1)
    }
}

/// How far old[a..] and new[b..] stay alike (stepping by `dir`), ending on an agreeing byte.
fn follow(old: &[u8], new: &[u8], a: usize, b: usize, max: usize, back: bool) -> usize {
    let (mut hist, mut good) = (u32::MAX, 0);
    let mut n = 0;
    while n < max {
        let (x, y) = if back { (old[a - 1 - n], new[b - 1 - n]) } else { (old[a + n], new[b + n]) };
        n += 1;
        hist = hist << 1 | (x == y) as u32;
        if x == y { if hist & 0xff == 0xff || n < WINDOW { good = n; } } else if hist.count_ones() < KEEP { break; }
    }
    if n == max && hist.count_ones() >= KEEP { good = good.max(n.min(max)); while good > 0 && !(if back { old[a - good] == new[b - good] } else { old[a + good - 1] == new[b + good - 1] }) { good -= 1; } }
    good
}

fn matches(old: &[u8], new: &[u8]) -> Vec<Copy> {
    let seeds = Seeds::new(old);
    let mut out: Vec<Copy> = Vec::new();
    let (mut i, mut done, mut near) = (0usize, 0usize, 0usize);
    while i < new.len() {
        // The same place in the old file is worth trying first after every copy.
        let Some(c) = seeds.find(old, new, i, near) else { i += 1; near += 1; continue };
        let back = follow(old, new, c, i, c.min(i - done), true);
        let ahead = follow(old, new, c, i, (old.len() - c).min(new.len() - i), false);
        let m = Copy { at: i - back, len: back + ahead, from: c - back };
        match out.last_mut() {
            // Same alignment as before with a short unlike stretch between: one longer copy.
            Some(l) if l.from + (m.at - l.at) == m.from && m.at - (l.at + l.len) < 64 => l.len = m.at + m.len - l.at,
            _ => out.push(m),
        }
        i = m.at + m.len;
        done = i;
        near = m.from + m.len;
    }
    out
}

/// Number coder: size class through a learned tree, then the leading bits learned too.
struct Num { class: Vec<Tree>, lead: Vec<Tree>, last: usize }
impl Num {
    fn new() -> Num { Num { class: vec![Tree::new(6); 33], lead: vec![Tree::new(4); 33], last: 0 } }
    fn enc(&mut self, e: &mut Enc, v: u32) {
        let k = 32 - v.leading_zeros();
        self.class[self.last].enc(e, k);
        self.last = k as usize;
        if k >= 2 {
            let rest = k - 1;
            let hi = rest.min(4);
            self.lead[k as usize].enc(e, (v >> (rest - hi) & ((1 << hi) - 1)) << (4 - hi));
            if rest > hi { e.direct(v & ((1 << (rest - hi)) - 1), rest - hi); }
        }
    }
    fn dec(&mut self, d: &mut Dec) -> u32 {
        let k = self.class[self.last].dec(d).min(32);
        self.last = k as usize;
        if k < 2 { return k; }
        let rest = k - 1;
        let hi = rest.min(4);
        let mut v = 1 << hi | self.lead[k as usize].dec(d) >> (4 - hi);
        if rest > hi { v = v << (rest - hi) | d.direct(rest - hi); }
        v
    }
}

/// Models for the differences inside copies. A changed address is a little run of non-zero
/// bytes; each is predicted from the byte before it and from the same byte of the last run.
struct Diffs { gap: Num, probs: Vec<u16>, end: Vec<u16>, last: [u8; 4], n: usize, prev: u8 }
impl Diffs {
    fn new() -> Diffs { Diffs { gap: Num::new(), probs: vec![PROB_INIT; 1 << 22], end: vec![PROB_INIT; 4096], last: [0; 4], n: 0, prev: 0 } }
    fn base(&self) -> usize { ((self.prev as usize) << 6 ^ (self.last[self.n.min(3)] as usize) << 2 ^ self.n.min(3)) & 0x3fff }
    fn step(&mut self, b: u8) { let k = self.n.min(3); self.last[k] = b; self.prev = b; self.n += 1; }
    fn start(&mut self) { self.n = 0; self.prev = 0; }
    fn end_at(&self) -> usize { (self.n.min(3) << 8 | self.prev as usize) & 4095 }
}

fn put(v: &mut Vec<u8>, x: usize) { v.extend_from_slice(&(x as u32).to_le_bytes()); }

/// A patch that turns `old` into `new`.
pub fn diff(old: &[u8], new: &[u8]) -> Vec<u8> {
    assert!(old.len() < MAX_LEN && new.len() < MAX_LEN, "files over 2 GB aren't handled");
    let copies = matches(old, new);
    let mut e = Enc::new();
    let (mut skip, mut len, mut jump, mut d) = (Num::new(), Num::new(), Num::new(), Diffs::new());
    let (mut at, mut near) = (0usize, 0i64);
    let mut fresh = Vec::new();
    for c in &copies {
        skip.enc(&mut e, (c.at - at) as u32);
        fresh.extend_from_slice(&new[at..c.at]);
        len.enc(&mut e, c.len as u32);
        let j = c.from as i64 - near;
        jump.enc(&mut e, ((j << 1) ^ (j >> 63)) as u32);
        // Differences: distance to the next one, then its bytes until the files agree again.
        let (o, n) = (&old[c.from..c.from + c.len], &new[c.at..c.at + c.len]);
        let mut i = 0;
        loop {
            let g = o[i..].iter().zip(&n[i..]).take_while(|(a, b)| a == b).count();
            d.gap.enc(&mut e, g as u32);
            i += g;
            if i >= c.len { break; }
            d.start();
            loop {
                let b = n[i].wrapping_sub(o[i]);
                let base = d.base() << 8;
                let mut m = 1usize;
                for k in (0..8).rev() { let bit = b >> k & 1; e.bit(&mut d.probs[base | m], bit as u32); m = m << 1 | bit as usize; }
                d.step(b);
                i += 1;
                let more = i < c.len && n[i] != o[i];
                let x = d.end_at();
                e.bit(&mut d.end[x], more as u32);
                if !more { break; }
            }
        }
        at = c.at + c.len;
        near = (c.from + c.len) as i64;
    }
    fresh.extend_from_slice(&new[at..]);
    let ops = e.finish();
    let fresh = pack(&fresh);
    let mut out = Vec::with_capacity(ops.len() + fresh.len() + 16);
    for x in [old.len(), new.len(), copies.len(), ops.len()] { put(&mut out, x); }
    out.extend_from_slice(&ops);
    out.extend_from_slice(&fresh);
    out
}

/// Rebuild `new` from `old` and a patch. Any damaged patch gives an error, never a panic;
/// whether the result is the *right* file is for the caller's checksum to say.
pub fn apply(old: &[u8], patch: &[u8]) -> Result<Vec<u8>, String> {
    let bad = || "damaged patch".to_string();
    let word = |i: usize| patch.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize).ok_or_else(bad);
    let (old_len, new_len, count, ops) = (word(0)?, word(1)?, word(2)?, word(3)?);
    if old_len != old.len() { return Err("this patch is for a different old file".into()); }
    if new_len >= MAX_LEN || count > new_len { return Err(bad()); }
    let fresh = unpack(patch.get(16 + ops..).ok_or_else(bad)?)?;
    let mut fresh = &fresh[..];
    let mut dec = Dec::new(&patch[16..16 + ops]);
    let (mut skip, mut len, mut jump, mut d) = (Num::new(), Num::new(), Num::new(), Diffs::new());
    let mut out = Vec::new();
    out.try_reserve_exact(new_len).map_err(|_| "not enough memory".to_string())?;
    let mut near = 0i64;
    for _ in 0..count {
        let (s, l, j) = (skip.dec(&mut dec) as usize, len.dec(&mut dec) as usize, jump.dec(&mut dec));
        let from = near + ((j >> 1) as i64 ^ -((j & 1) as i64));
        if s > fresh.len() || out.len() + s + l > new_len || from < 0 || from as usize + l > old.len() || dec.overran() { return Err(bad()); }
        out.extend_from_slice(&fresh[..s]);
        fresh = &fresh[s..];
        let from = from as usize;
        let start = out.len();
        out.extend_from_slice(&old[from..from + l]);
        let part = &mut out[start..];
        let mut i = 0usize;
        loop {
            i += d.gap.dec(&mut dec) as usize;
            if i >= l { if i > l { return Err(bad()); } break; }
            d.start();
            loop {
                let base = d.base() << 8;
                let mut m = 1usize;
                for _ in 0..8 { m = m << 1 | dec.bit(&mut d.probs[base | m]) as usize; }
                let b = m as u8;
                part[i] = part[i].wrapping_add(b);
                d.step(b);
                i += 1;
                let x = d.end_at();
                if dec.bit(&mut d.end[x]) == 0 { break; }
                if i >= l { return Err(bad()); }
            }
            if dec.overran() { return Err(bad()); }
        }
        near = (from + l) as i64;
    }
    out.extend_from_slice(fresh);
    if out.len() != new_len { return Err(bad()); }
    Ok(out)
}

const CHUNK: usize = 1 << 20;

/// Pack brand-new data with the twin codec's model.
pub fn pack(data: &[u8]) -> Vec<u8> {
    let mut t = Twin::new(1 << 26);
    let mut out = Vec::new();
    for c in data.chunks(CHUNK) { let f = t.pack(c); put(&mut out, f.len()); out.extend_from_slice(&f); }
    out
}

pub fn unpack(mut b: &[u8]) -> Result<Vec<u8>, String> {
    let mut t = Twin::new(1 << 26);
    let mut out = Vec::new();
    while !b.is_empty() {
        let n = b.get(..4).map(|x| u32::from_le_bytes(x.try_into().unwrap()) as usize).ok_or("damaged patch")?;
        let f = b.get(4..4 + n).ok_or("damaged patch")?;
        out.extend_from_slice(&t.unpack(f).map_err(|e| format!("damaged patch: {e:?}"))?);
        b = &b[4 + n..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn noise(n: usize, mut s: u64) -> Vec<u8> { (0..n).map(|_| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; (s >> 32) as u8 }).collect() }
    fn both(old: &[u8], new: &[u8]) -> usize { let p = diff(old, new); assert!(apply(old, &p).unwrap() == new); p.len() }

    /// A made-up program: code with a 4-byte address every 24 bytes; then 100 bytes are inserted
    /// early on, so everything moves and half the addresses change by 100.
    #[test]
    fn shifted_addresses_cost_almost_nothing() {
        let mut old = noise(2_000_000, 1);
        let mut new = old.clone();
        for (k, i) in (0..old.len() - 8).step_by(24).enumerate() {
            let a = (k as u32).wrapping_mul(977) % 1_000_000;
            old[i..i + 4].copy_from_slice(&a.to_le_bytes());
            new[i..i + 4].copy_from_slice(&(a + if k % 2 == 0 { 100 } else { 0 }).to_le_bytes());
        }
        new.splice(5000..5000, noise(100, 9));
        let n = both(&old, &new);
        println!("2 MB program, 41,666 addresses moved: {n} byte patch");
        assert!(n < 40_000, "{n}");
    }

    #[test]
    fn edge_cases_round_trip_and_damage_is_caught() {
        let a = noise(50_000, 3);
        for (o, n) in [(&a[..], &a[..]), (&[], &a), (&a, &[]), (&[], &[]), (&a[..5], &a[..9]), (&a[..30_000], &a[10_000..]), (&vec![0; 40_000], &vec![0; 70_000])] { both(o, n); }
        assert!(both(&a, &a) < 200);
        let mut moved = a[25_000..].to_vec(); moved.extend(&a[..25_000]); assert!(both(&a, &moved) < 300);
        let mut b = a.clone(); for i in (0..b.len()).step_by(777) { b[i] ^= 0x55; }
        let p = diff(&a, &b);
        assert!(apply(&a[1..], &p).is_err());
        for k in 0..p.len().min(3000) { let mut q = p.clone(); q[k] ^= 0x41; let _ = apply(&a, &q); let _ = apply(&a, &p[..k]); } // no panic, no hang
    }
}
