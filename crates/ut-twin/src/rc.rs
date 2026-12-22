//! Adaptive binary range coder (LZMA-style). Every bit is coded with a probability that adapts
//! to what came before, so well-predicted bits cost a small fraction of a bit.

pub const PROB_INIT: u16 = 1024; // probabilities are 11-bit: 1024 = 50%
const MOVE: u32 = 5;
const TOP: u32 = 1 << 24;

pub struct Enc { low: u64, range: u32, cache: u8, cache_size: u64, pub out: Vec<u8> }

impl Default for Enc { fn default() -> Self { Self::new() } }

impl Enc {
    pub fn new() -> Self { Enc { low: 0, range: 0xFFFF_FFFF, cache: 0, cache_size: 1, out: Vec::new() } }

    fn shift_low(&mut self) {
        if (self.low as u32) < 0xFF00_0000 || (self.low >> 32) != 0 {
            let carry = (self.low >> 32) as u8;
            let mut temp = self.cache;
            loop {
                self.out.push(temp.wrapping_add(carry));
                temp = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 { break; }
            }
            self.cache = (self.low >> 24) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }

    pub fn bit(&mut self, p: &mut u16, bit: u32) {
        let bound = (self.range >> 11) * (*p as u32);
        if bit == 0 {
            self.range = bound;
            *p += ((2048 - *p as u32) >> MOVE) as u16;
        } else {
            self.low += bound as u64;
            self.range -= bound;
            *p -= *p >> MOVE;
        }
        while self.range < TOP { self.range <<= 8; self.shift_low(); }
    }

    /// Equiprobable bits (no model), most significant first.
    pub fn direct(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            self.range >>= 1;
            if (v >> i) & 1 == 1 { self.low += self.range as u64; }
            while self.range < TOP { self.range <<= 8; self.shift_low(); }
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 { self.shift_low(); }
        self.out
    }
}

pub struct Dec<'a> { buf: &'a [u8], pos: usize, range: u32, code: u32 }

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        let mut d = Dec { buf, pos: 0, range: 0xFFFF_FFFF, code: 0 };
        for _ in 0..5 { d.code = (d.code << 8) | d.next() as u32; }
        d
    }
    fn next(&mut self) -> u8 { let b = self.buf.get(self.pos).copied().unwrap_or(0); self.pos += 1; b }
    /// True if the decoder read past the end of its input (corrupt or truncated data).
    pub fn overran(&self) -> bool { self.pos > self.buf.len() + 4 }

    pub fn bit(&mut self, p: &mut u16) -> u32 {
        let bound = (self.range >> 11) * (*p as u32);
        let b = if self.code < bound {
            self.range = bound;
            *p += ((2048 - *p as u32) >> MOVE) as u16;
            0
        } else {
            self.code -= bound;
            self.range -= bound;
            *p -= *p >> MOVE;
            1
        };
        while self.range < TOP { self.range <<= 8; self.code = (self.code << 8) | self.next() as u32; }
        b
    }

    pub fn direct(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            self.range >>= 1;
            let b = if self.code >= self.range { self.code -= self.range; 1 } else { 0 };
            v = (v << 1) | b;
            while self.range < TOP { self.range <<= 8; self.code = (self.code << 8) | self.next() as u32; }
        }
        v
    }
}

/// A bit tree: codes an n-bit symbol with one adaptive probability per tree node.
#[derive(Clone)]
pub struct Tree { bits: u32, p: Vec<u16> }

impl Tree {
    pub fn new(bits: u32) -> Self { Tree { bits, p: vec![PROB_INIT; 1 << bits] } }
    pub fn probs(&self) -> &[u16] { &self.p }
    pub fn probs_mut(&mut self) -> &mut [u16] { &mut self.p }
    pub fn enc(&mut self, e: &mut Enc, v: u32) {
        let mut m = 1usize;
        for i in (0..self.bits).rev() { let b = (v >> i) & 1; e.bit(&mut self.p[m], b); m = (m << 1) | b as usize; }
    }
    pub fn dec(&mut self, d: &mut Dec) -> u32 {
        let mut m = 1usize;
        for _ in 0..self.bits { m = (m << 1) | d.bit(&mut self.p[m]) as usize; }
        (m - (1 << self.bits)) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_bits_and_direct() {
        let mut e = Enc::new();
        let mut p = [PROB_INIT; 4];
        let mut t = Tree::new(8);
        let data: Vec<u32> = (0..5000u32).map(|i| (i * 2654435761u32) >> 13).collect();
        for &v in &data { e.bit(&mut p[(v & 3) as usize], v & 1); t.enc(&mut e, v & 0xFF); e.direct(v & 0xFFF, 12); }
        let out = e.finish();
        let mut d = Dec::new(&out);
        let mut p = [PROB_INIT; 4];
        let mut t = Tree::new(8);
        for &v in &data {
            assert_eq!(d.bit(&mut p[(v & 3) as usize]), v & 1);
            assert_eq!(t.dec(&mut d), v & 0xFF);
            assert_eq!(d.direct(12), v & 0xFFF);
        }
    }
    #[test]
    fn predictable_bits_are_cheap() {
        let mut e = Enc::new();
        let mut p = PROB_INIT;
        for _ in 0..80_000 { e.bit(&mut p, 0); }
        let n = e.finish().len();
        assert!(n < 300, "80k predictable bits (10 000 bytes raw) should cost ~220 bytes, got {n}");
    }
}
