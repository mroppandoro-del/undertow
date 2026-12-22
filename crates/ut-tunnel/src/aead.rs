//! ChaCha20-Poly1305 (RFC 8439) from scratch, checked against the RFC's test vectors.
//!
//! Used to encrypt and authenticate every tunnel packet. Std only; constant-time tag compare.

fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]); s[d] ^= s[a]; s[d] = s[d].rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]); s[b] ^= s[c]; s[b] = s[b].rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]); s[d] ^= s[a]; s[d] = s[d].rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]); s[b] ^= s[c]; s[b] = s[b].rotate_left(7);
}

/// One 64-byte ChaCha20 block.
pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut s = [0u32; 16];
    s[..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    for i in 0..8 { s[4 + i] = u32::from_le_bytes(key[4 * i..4 * i + 4].try_into().unwrap()); }
    s[12] = counter;
    for i in 0..3 { s[13 + i] = u32::from_le_bytes(nonce[4 * i..4 * i + 4].try_into().unwrap()); }
    let init = s;
    for _ in 0..10 {
        qr(&mut s, 0, 4, 8, 12); qr(&mut s, 1, 5, 9, 13); qr(&mut s, 2, 6, 10, 14); qr(&mut s, 3, 7, 11, 15);
        qr(&mut s, 0, 5, 10, 15); qr(&mut s, 1, 6, 11, 12); qr(&mut s, 2, 7, 8, 13); qr(&mut s, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 { out[4 * i..4 * i + 4].copy_from_slice(&s[i].wrapping_add(init[i]).to_le_bytes()); }
    out
}

/// XOR `data` with the ChaCha20 keystream starting at block `counter`.
pub fn chacha20_xor(key: &[u8; 32], counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    for (i, chunk) in data.chunks_mut(64).enumerate() {
        let ks = chacha20_block(key, counter.wrapping_add(i as u32), nonce);
        for (b, k) in chunk.iter_mut().zip(ks.iter()) { *b ^= k; }
    }
}

/// Poly1305 one-time authenticator (26-bit limbs).
pub fn poly1305(key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let le = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
    let r0 = le(&key[0..4]) & 0x3ff_ffff;
    let r1 = (le(&key[3..7]) >> 2) & 0x3ff_ff03;
    let r2 = (le(&key[6..10]) >> 4) & 0x3ff_c0ff;
    let r3 = (le(&key[9..13]) >> 6) & 0x3f0_3fff;
    let r4 = (le(&key[12..16]) >> 8) & 0x00f_ffff;
    let (s1, s2, s3, s4) = (r1 * 5, r2 * 5, r3 * 5, r4 * 5);
    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u32, 0u32, 0u32, 0u32, 0u32);
    for chunk in msg.chunks(16) {
        let mut b = [0u8; 17];
        b[..chunk.len()].copy_from_slice(chunk);
        b[chunk.len()] = 1;
        h0 += le(&b[0..4]) & 0x3ff_ffff;
        h1 += (le(&b[3..7]) >> 2) & 0x3ff_ffff;
        h2 += (le(&b[6..10]) >> 4) & 0x3ff_ffff;
        h3 += (le(&b[9..13]) >> 6) & 0x3ff_ffff;
        h4 += (le(&b[12..16]) >> 8) | ((b[16] as u32) << 24);
        let m = |a: u32, b: u32| a as u64 * b as u64;
        let d0 = m(h0, r0) + m(h1, s4) + m(h2, s3) + m(h3, s2) + m(h4, s1);
        let mut d1 = m(h0, r1) + m(h1, r0) + m(h2, s4) + m(h3, s3) + m(h4, s2);
        let mut d2 = m(h0, r2) + m(h1, r1) + m(h2, r0) + m(h3, s4) + m(h4, s3);
        let mut d3 = m(h0, r3) + m(h1, r2) + m(h2, r1) + m(h3, r0) + m(h4, s4);
        let mut d4 = m(h0, r4) + m(h1, r3) + m(h2, r2) + m(h3, r1) + m(h4, r0);
        let mut c = (d0 >> 26) as u32; h0 = d0 as u32 & 0x3ff_ffff;
        d1 += c as u64; c = (d1 >> 26) as u32; h1 = d1 as u32 & 0x3ff_ffff;
        d2 += c as u64; c = (d2 >> 26) as u32; h2 = d2 as u32 & 0x3ff_ffff;
        d3 += c as u64; c = (d3 >> 26) as u32; h3 = d3 as u32 & 0x3ff_ffff;
        d4 += c as u64; c = (d4 >> 26) as u32; h4 = d4 as u32 & 0x3ff_ffff;
        h0 += c * 5; c = h0 >> 26; h0 &= 0x3ff_ffff;
        h1 += c;
    }
    // Full carry, then compute h - p and select.
    let mut c = h1 >> 26; h1 &= 0x3ff_ffff;
    h2 += c; c = h2 >> 26; h2 &= 0x3ff_ffff;
    h3 += c; c = h3 >> 26; h3 &= 0x3ff_ffff;
    h4 += c; c = h4 >> 26; h4 &= 0x3ff_ffff;
    h0 += c * 5; c = h0 >> 26; h0 &= 0x3ff_ffff;
    h1 += c;
    let mut g0 = h0.wrapping_add(5); c = g0 >> 26; g0 &= 0x3ff_ffff;
    let mut g1 = h1.wrapping_add(c); c = g1 >> 26; g1 &= 0x3ff_ffff;
    let mut g2 = h2.wrapping_add(c); c = g2 >> 26; g2 &= 0x3ff_ffff;
    let mut g3 = h3.wrapping_add(c); c = g3 >> 26; g3 &= 0x3ff_ffff;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);
    let mask = (g4 >> 31).wrapping_sub(1); // all ones if h >= p
    let nm = !mask;
    h0 = (h0 & nm) | (g0 & mask); h1 = (h1 & nm) | (g1 & mask); h2 = (h2 & nm) | (g2 & mask);
    h3 = (h3 & nm) | (g3 & mask); h4 = (h4 & nm) | (g4 & mask);
    let w0 = h0 | (h1 << 26);
    let w1 = (h1 >> 6) | (h2 << 20);
    let w2 = (h2 >> 12) | (h3 << 14);
    let w3 = (h3 >> 18) | (h4 << 8);
    let mut f: u64 = w0 as u64 + le(&key[16..20]) as u64;
    let o0 = f as u32; f = (f >> 32) + w1 as u64 + le(&key[20..24]) as u64;
    let o1 = f as u32; f = (f >> 32) + w2 as u64 + le(&key[24..28]) as u64;
    let o2 = f as u32; f = (f >> 32) + w3 as u64 + le(&key[28..32]) as u64;
    let o3 = f as u32;
    let mut out = [0u8; 16];
    for (i, v) in [o0, o1, o2, o3].iter().enumerate() { out[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes()); }
    out
}

fn tag(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let otk: [u8; 32] = chacha20_block(key, 0, nonce)[..32].try_into().unwrap();
    let mut mac = Vec::with_capacity(aad.len() + ct.len() + 48);
    mac.extend_from_slice(aad);
    mac.resize(mac.len().div_ceil(16) * 16, 0);
    mac.extend_from_slice(ct);
    mac.resize(mac.len().div_ceil(16) * 16, 0);
    mac.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    mac.extend_from_slice(&(ct.len() as u64).to_le_bytes());
    poly1305(&otk, &mac)
}

/// Encrypt `data` in place and return the 16-byte tag.
pub fn seal(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut [u8]) -> [u8; 16] {
    chacha20_xor(key, 1, nonce, data);
    tag(key, nonce, aad, data)
}

/// Verify the tag and decrypt in place. Returns false (data untouched) if the tag is wrong.
pub fn open(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], t: &[u8]) -> bool {
    let want = tag(key, nonce, aad, data);
    if t.len() != 16 || want.iter().zip(t).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 { return false; }
    chacha20_xor(key, 1, nonce, data);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn unhex(s: &str) -> Vec<u8> { let s: String = s.split_whitespace().collect(); (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect() }

    #[test]
    fn rfc8439_block_2_3_2() {
        let key: [u8; 32] = unhex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f").try_into().unwrap();
        let nonce: [u8; 12] = unhex("000000090000004a00000000").try_into().unwrap();
        let b = chacha20_block(&key, 1, &nonce);
        assert_eq!(b.to_vec(), unhex("10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4e d2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e"));
    }

    #[test]
    fn rfc8439_poly1305_2_5_2() {
        let key: [u8; 32] = unhex("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b").try_into().unwrap();
        assert_eq!(poly1305(&key, b"Cryptographic Forum Research Group").to_vec(), unhex("a8061dc1305136c6c22b8baf0c0127a9"));
    }

    #[test]
    fn rfc8439_aead_2_8_2() {
        let key: [u8; 32] = unhex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f").try_into().unwrap();
        let nonce: [u8; 12] = unhex("070000004041424344454647").try_into().unwrap();
        let aad = unhex("50515253c0c1c2c3c4c5c6c7");
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
        let mut data = pt.clone();
        let t = seal(&key, &nonce, &aad, &mut data);
        assert_eq!(data[..16].to_vec(), unhex("d31a8d34648e60db7b86afbc53ef7ec2"));
        assert_eq!(t.to_vec(), unhex("1ae10b594f09e26a7e902ecbd0600691"));
        assert!(open(&key, &nonce, &aad, &mut data, &t));
        assert_eq!(data, pt);
        let mut bad = data.clone();
        seal(&key, &nonce, &aad, &mut bad);
        bad[3] ^= 1;
        assert!(!open(&key, &nonce, &aad, &mut bad, &t));
    }
}
