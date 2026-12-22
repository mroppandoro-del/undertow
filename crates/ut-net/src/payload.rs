//! Deterministic application payloads for tests, benches and demos.

fn stream_byte(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Deterministic content for bulk symbol idx (so the receiver can verify every byte).
pub fn fill_bulk(idx: u32, buf: &mut [u8]) {
    let mut s = 0x9E37_79B9_7F4A_7C15u64 ^ ((idx as u64 + 1) * 0x1000_0000_01B3);
    for chunk in buf.chunks_mut(8) {
        let v = stream_byte(&mut s).to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}

pub fn check_bulk(idx: u32, buf: &[u8]) -> bool {
    let mut want = vec![0u8; buf.len()];
    fill_bulk(idx, &mut want);
    want == buf
}

/// Message symbols start with msg_seq u32 | sent_us u64 (big-endian), then fill bytes.
pub fn write_msg(msg_seq: u32, sent_us: u64, buf: &mut [u8]) {
    if buf.len() < 12 { return; }
    buf[..4].copy_from_slice(&msg_seq.to_be_bytes());
    buf[4..12].copy_from_slice(&sent_us.to_be_bytes());
    fill_bulk(msg_seq, &mut buf[12..]);
}

pub fn read_msg(buf: &[u8]) -> Option<(u32, u64)> {
    if buf.len() < 12 { return None; }
    let seq = u32::from_be_bytes(buf[..4].try_into().ok()?);
    let t = u64::from_be_bytes(buf[4..12].try_into().ok()?);
    Some((seq, t))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bulk_roundtrip() {
        let mut b = vec![0u8; 1200];
        fill_bulk(42, &mut b);
        assert!(check_bulk(42, &b));
        assert!(!check_bulk(43, &b));
    }
    #[test]
    fn msg_roundtrip() {
        let mut b = vec![0u8; 100];
        write_msg(7, 123_456, &mut b);
        assert_eq!(read_msg(&b), Some((7, 123_456)));
    }
}
