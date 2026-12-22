//! GF(2^8) with polynomial 0x11D (x^8 + x^4 + x^3 + x^2 + 1) and generator 2.
//!
//! All tables are computed at compile time (`const fn`), so there is no runtime initialisation
//! and no synchronisation on the hot path. `mul_add_row` and `scale_row` do one lookup in a
//! 256-byte row of the 256x256 multiplication table per byte.

/// The reduction polynomial (including the x^8 term).
pub const POLY: u16 = 0x11D;

/// `EXP[i] = 2^i` for i in 0..510 (doubled so `EXP[log a + log b]` needs no modulo).
static EXP: [u8; 512] = build_exp();
/// `LOG[a] = log_2(a)` for a != 0. `LOG[0]` is unused (0).
static LOG: [u8; 256] = build_log();
/// `MUL[a][b] = a * b`.
static MUL: [[u8; 256]; 256] = build_mul();
/// `INV[a] = a^-1` for a != 0, `INV[0] = 0` (unused).
static INV: [u8; 256] = build_inv();

const fn build_exp() -> [u8; 512] {
    let mut t = [0u8; 512];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 512 {
        t[i] = x as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= POLY;
        }
        i += 1;
    }
    t
}

const fn build_log() -> [u8; 256] {
    let exp = build_exp();
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 255 {
        t[exp[i] as usize] = i as u8;
        i += 1;
    }
    t
}

const fn build_mul() -> [[u8; 256]; 256] {
    let exp = build_exp();
    let log = build_log();
    let mut t = [[0u8; 256]; 256];
    let mut a = 1;
    while a < 256 {
        let mut b = 1;
        while b < 256 {
            t[a][b] = exp[log[a] as usize + log[b] as usize];
            b += 1;
        }
        a += 1;
    }
    t
}

const fn build_inv() -> [u8; 256] {
    let exp = build_exp();
    let log = build_log();
    let mut t = [0u8; 256];
    let mut a = 1;
    while a < 256 {
        t[a] = exp[(255 - log[a] as usize) % 255];
        a += 1;
    }
    t
}

/// `a * b` in GF(2^8).
#[inline]
pub fn mul(a: u8, b: u8) -> u8 {
    MUL[a as usize][b as usize]
}

/// Multiplicative inverse. Panics only on `a == 0` (programmer error).
#[inline]
pub fn inv(a: u8) -> u8 {
    assert!(a != 0, "gf256::inv(0)");
    INV[a as usize]
}

/// `a / b` in GF(2^8). Panics if `b == 0` (programmer error).
#[inline]
pub fn div(a: u8, b: u8) -> u8 {
    assert!(b != 0, "gf256::div by 0");
    if a == 0 {
        return 0;
    }
    EXP[LOG[a as usize] as usize + 255 - LOG[b as usize] as usize]
}

/// `2^i` (the generator raised to `i`, i taken mod 255).
#[inline]
pub fn exp(i: usize) -> u8 {
    EXP[i % 255]
}

/// Discrete log base 2 of a nonzero element. Panics on 0 (programmer error).
#[inline]
pub fn log(a: u8) -> u8 {
    assert!(a != 0, "gf256::log(0)");
    LOG[a as usize]
}

/// `dst[i] ^= c * src[i]` for all i (`dst.len() == src.len()`). `c == 0` is a no-op, `c == 1`
/// is XOR. If the lengths differ (programmer error), only the common prefix is processed.
#[inline]
pub fn mul_add_row(dst: &mut [u8], src: &[u8], c: u8) {
    debug_assert_eq!(dst.len(), src.len(), "mul_add_row length mismatch");
    match c {
        0 => {}
        1 => xor_row(dst, src),
        _ => {
            let t = &MUL[c as usize];
            let n = dst.len().min(src.len());
            let (dst, src) = (&mut dst[..n], &src[..n]);
            let mut dc = dst.chunks_exact_mut(8);
            let mut sc = src.chunks_exact(8);
            for (d, s) in (&mut dc).zip(&mut sc) {
                // Unrolled by 8: independent lookups let the CPU overlap the loads.
                d[0] ^= t[s[0] as usize];
                d[1] ^= t[s[1] as usize];
                d[2] ^= t[s[2] as usize];
                d[3] ^= t[s[3] as usize];
                d[4] ^= t[s[4] as usize];
                d[5] ^= t[s[5] as usize];
                d[6] ^= t[s[6] as usize];
                d[7] ^= t[s[7] as usize];
            }
            for (d, s) in dc.into_remainder().iter_mut().zip(sc.remainder()) {
                *d ^= t[*s as usize];
            }
        }
    }
}

/// `dst[i] ^= src[i]` (the compiler vectorises this loop).
#[inline]
fn xor_row(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= *s;
    }
}

/// `row[i] = c * row[i]`.
#[inline]
pub fn scale_row(row: &mut [u8], c: u8) {
    match c {
        0 => row.fill(0),
        1 => {}
        _ => {
            let t = &MUL[c as usize];
            for x in row.iter_mut() {
                *x = t[*x as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference: carry-less multiply then reduce mod 0x11D, bit by bit.
    fn slow_mul(a: u8, b: u8) -> u8 {
        let mut prod: u16 = 0;
        for i in 0..8 {
            if b & (1 << i) != 0 {
                prod ^= (a as u16) << i;
            }
        }
        for bit in (8..16).rev() {
            if prod & (1 << bit) != 0 {
                prod ^= POLY << (bit - 8);
            }
        }
        prod as u8
    }

    #[test]
    fn table_matches_slow_mul_exhaustive() {
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                assert_eq!(mul(a, b), slow_mul(a, b), "a={a} b={b}");
            }
        }
    }

    #[test]
    fn inverse_exhaustive() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1, "a={a}");
            assert_eq!(div(1, a), inv(a));
            assert_eq!(div(a, a), 1);
            assert_eq!(div(0, a), 0);
        }
    }

    #[test]
    fn division_exhaustive() {
        for a in 0..=255u8 {
            for b in 1..=255u8 {
                assert_eq!(mul(div(a, b), b), a, "a={a} b={b}");
            }
        }
    }

    #[test]
    fn generator_has_order_255() {
        let mut seen = [false; 256];
        for i in 0..255 {
            let e = exp(i);
            assert!(!seen[e as usize], "2^{i} repeats");
            seen[e as usize] = true;
            assert_eq!(log(e) as usize, i);
        }
        assert!(!seen[0]);
        assert_eq!(exp(255), 1);
    }

    #[test]
    fn field_axioms_spot_checks() {
        // Deterministic pseudo-random triples (simple LCG, no external crates).
        let mut s: u32 = 12345;
        let mut next = || {
            s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (s >> 16) as u8
        };
        for _ in 0..100_000 {
            let (a, b, c) = (next(), next(), next());
            assert_eq!(mul(a, b ^ c), mul(a, b) ^ mul(a, c)); // distributivity
            assert_eq!(mul(a, mul(b, c)), mul(mul(a, b), c)); // associativity
            assert_eq!(mul(a, b), mul(b, a)); // commutativity
        }
        for a in 0..=255u8 {
            assert_eq!(mul(a, 1), a);
            assert_eq!(mul(a, 0), 0);
        }
    }

    #[test]
    fn row_ops_match_scalar() {
        for len in [0usize, 1, 7, 8, 9, 63, 1200] {
            let src: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let base: Vec<u8> = (0..len).map(|i| (i * 101 + 3) as u8).collect();
            for c in [0u8, 1, 2, 0x53, 0xFF] {
                let mut dst = base.clone();
                mul_add_row(&mut dst, &src, c);
                for i in 0..len {
                    assert_eq!(dst[i], base[i] ^ mul(c, src[i]));
                }
                let mut row = base.clone();
                scale_row(&mut row, c);
                for i in 0..len {
                    assert_eq!(row[i], mul(c, base[i]));
                }
            }
        }
    }
}
