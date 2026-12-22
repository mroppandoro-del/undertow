//! Bit-exact coefficient generator (see SPEC.md).
//!
//! Sender and receiver derive the coefficients of a repair from `(seed, start)` alone, so the
//! coefficients never travel on the wire. Any reimplementation (e.g. a Python reference) must
//! reproduce these functions exactly; known-answer values are in the tests below.

/// One step of SplitMix64: advances `state` and returns the next output.
#[inline]
pub fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// xoshiro128** 1.1 (32-bit outputs), seeded through SplitMix64.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xoshiro128ss {
    s: [u32; 4],
}

impl Xoshiro128ss {
    /// Seed from a u64 by drawing two SplitMix64 outputs. An all-zero state becomes `[1,0,0,0]`.
    pub fn from_seed_u64(seed: u64) -> Self {
        let mut x = seed;
        let a = splitmix64(&mut x);
        let b = splitmix64(&mut x);
        let mut s = [a as u32, (a >> 32) as u32, b as u32, (b >> 32) as u32];
        if s == [0, 0, 0, 0] {
            s[0] = 1;
        }
        Xoshiro128ss { s }
    }

    /// Next 32-bit output.
    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        let s = &mut self.s;
        let result = s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = s[1] << 9;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = s[3].rotate_left(11);
        result
    }

    /// Next repair coefficient, uniform-ish in 1..=255 (`1 + next_u32() % 255`).
    #[inline]
    pub fn next_coeff(&mut self) -> u8 {
        1 + (self.next_u32() % 255) as u8
    }
}

/// The generator used for a repair over `[start, ..)` with coefficient seed `seed`.
#[inline]
pub fn repair_rng(seed: u32, start: u32) -> Xoshiro128ss {
    Xoshiro128ss::from_seed_u64(((seed as u64) << 32) | start as u64)
}

/// Coefficients for a repair over symbols [start, start+len): out[k] multiplies symbol start+k.
/// out is cleared and filled with len values, each in 1..=255.
pub fn repair_coeffs(seed: u32, start: u32, len: u16, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(len as usize);
    let mut rng = repair_rng(seed, start);
    for _ in 0..len {
        out.push(rng.next_coeff());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Independent straightforward reference using u128 arithmetic and explicit masks ----
    const M64: u128 = (1u128 << 64) - 1;
    const M32: u64 = 0xFFFF_FFFF;

    fn ref_splitmix(state: &mut u128) -> u128 {
        *state = (*state + 0x9E3779B97F4A7C15) & M64;
        let mut z = *state;
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & M64;
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & M64;
        z ^ (z >> 31)
    }

    fn ref_rotl(x: u64, k: u32) -> u64 {
        ((x << k) | (x >> (32 - k))) & M32
    }

    fn ref_seed(seed: u64) -> [u64; 4] {
        let mut x = seed as u128;
        let a = ref_splitmix(&mut x);
        let b = ref_splitmix(&mut x);
        let mut s = [
            (a as u64) & M32,
            ((a >> 32) as u64) & M32,
            (b as u64) & M32,
            ((b >> 32) as u64) & M32,
        ];
        if s == [0, 0, 0, 0] {
            s[0] = 1;
        }
        s
    }

    fn ref_next(s: &mut [u64; 4]) -> u64 {
        let result = (ref_rotl((s[1] * 5) & M32, 7) * 9) & M32;
        let t = (s[1] << 9) & M32;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = ref_rotl(s[3], 11);
        result
    }

    fn ref_coeffs(seed: u32, start: u32, len: u16) -> Vec<u8> {
        let mut s = ref_seed(((seed as u64) << 32) | start as u64);
        (0..len).map(|_| (1 + ref_next(&mut s) % 255) as u8).collect()
    }

    #[test]
    fn splitmix_matches_reference() {
        let mut a = 0u64;
        let mut b = 0u128;
        for _ in 0..1000 {
            assert_eq!(splitmix64(&mut a) as u128, ref_splitmix(&mut b));
        }
        // Published SplitMix64 outputs for seed 0 (also printed in the core builder report).
        let mut x = 0u64;
        assert_eq!(splitmix64(&mut x), 0xE220_A839_7B1D_CDAF);
        assert_eq!(splitmix64(&mut x), 0x6E78_9E6A_A1B9_65F4);
    }

    #[test]
    fn xoshiro_matches_reference() {
        for seed in [0u64, 1, 42, u64::MAX, 0x1234_5678_9ABC_DEF0] {
            let mut r = Xoshiro128ss::from_seed_u64(seed);
            let mut s = ref_seed(seed);
            for _ in 0..1000 {
                assert_eq!(r.next_u32() as u64, ref_next(&mut s));
            }
        }
    }

    #[test]
    fn repair_coeffs_match_reference_and_range() {
        let mut out = vec![9, 9, 9];
        for (seed, start, len) in [(0x1234_5678u32, 1000u32, 8u16), (0, 0, 1), (7, u32::MAX, 300), (u32::MAX, 5, 0)] {
            repair_coeffs(seed, start, len, &mut out);
            assert_eq!(out.len(), len as usize);
            assert!(out.iter().all(|&c| c >= 1));
            assert_eq!(out, ref_coeffs(seed, start, len));
        }
    }

    /// Prints the known-answer values that an external reference implementation should match.
    #[test]
    fn print_known_answers() {
        let mut out = Vec::new();
        repair_coeffs(0x1234_5678, 1000, 8, &mut out);
        let mut r = Xoshiro128ss::from_seed_u64(0);
        let x: Vec<u32> = (0..4).map(|_| r.next_u32()).collect();
        println!("repair_coeffs(0x12345678, 1000, 8) = {out:?}");
        println!("Xoshiro128ss::from_seed_u64(0) first 4 next_u32 = {x:?}");
    }
}
