//! Packet format (big-endian). See SPEC.md.
//!
//! Every packet starts with a fixed 24-byte [`Header`]. Source and Repair bodies are exactly
//! `symbol_size` bytes; Feedback and Ctrl bodies are encoded by [`Feedback`] and [`Ctrl`].
//! Parsing never panics: malformed input yields a [`WireError`]. Trailing bytes after a complete
//! Feedback or Ctrl body are ignored.

/// Protocol version carried in byte 0 of every header.
pub const VERSION: u8 = 1;
/// Length of the fixed packet header in bytes.
pub const HEADER_LEN: usize = 24;
/// Length of a Feedback body without SACK ranges.
pub const FEEDBACK_FIXED_LEN: usize = 43;
/// Maximum number of SACK ranges in a Feedback body.
pub const MAX_SACK: usize = 32;
/// Length of a Ctrl body.
pub const CTRL_LEN: usize = 8;

/// Packet type, byte 1 of the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PacketType {
    /// A systematic source symbol.
    #[default]
    Source = 0,
    /// A random linear combination of a window of source symbols.
    Repair = 1,
    /// Receiver feedback.
    Feedback = 2,
    /// Probe packet (used by `undertow probe`).
    Probe = 3,
    /// Control (Hello / Fin / FinAck / Keepalive).
    Ctrl = 4,
}

impl PacketType {
    /// Decode a type byte.
    pub fn from_u8(b: u8) -> Option<PacketType> {
        Some(match b {
            0 => PacketType::Source,
            1 => PacketType::Repair,
            2 => PacketType::Feedback,
            3 => PacketType::Probe,
            4 => PacketType::Ctrl,
            _ => return None,
        })
    }
}

/// Header flag bits.
pub mod flags {
    /// Last source symbol of the stream.
    pub const LAST: u8 = 1;
    /// Repair sent because a deadline is near.
    pub const DEADLINE: u8 = 2;
    /// ARQ retransmission of a source symbol.
    pub const RETX: u8 = 4;
    /// Tail-probe repair.
    pub const TAIL: u8 = 8;
}

/// The fixed 24-byte packet header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Header {
    /// Packet type.
    pub ptype: PacketType,
    /// Stream identifier.
    pub stream_id: u16,
    /// Path identifier.
    pub path_id: u8,
    /// Flag bits, see [`flags`].
    pub flags: u8,
    /// Per-path send sequence, for loss/RTT accounting only.
    pub pkt_seq: u32,
    /// Source: symbol index. Repair: window start.
    pub sym_idx: u32,
    /// Repair: number of symbols combined. Else 0.
    pub win_len: u16,
    /// Repair: coefficient seed. Else 0.
    pub seed: u32,
    /// Sender clock, microseconds, truncated to u32 (wraps; use wrapping_sub).
    pub tx_us: u32,
}

/// Parse failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// Buffer shorter than the fixed part of the structure.
    TooShort,
    /// Header version byte is not [`VERSION`].
    BadVersion,
    /// Unknown packet type.
    BadType,
    /// Body fields are invalid (e.g. n_sack > 32, unknown ctrl kind).
    BadBody,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            WireError::TooShort => "packet too short",
            WireError::BadVersion => "bad protocol version",
            WireError::BadType => "unknown packet type",
            WireError::BadBody => "malformed packet body",
        };
        f.write_str(s)
    }
}

impl std::error::Error for WireError {}

/// Bounds-checked big-endian reader over a byte slice.
struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        if self.buf.len() < N {
            return Err(WireError::TooShort);
        }
        let (head, rest) = self.buf.split_at(N);
        self.buf = rest;
        let mut a = [0u8; N];
        a.copy_from_slice(head);
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_be_bytes(self.take()?))
    }
    fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_be_bytes(self.take()?))
    }
    fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_be_bytes(self.take()?))
    }
}

impl Header {
    /// Append exactly [`HEADER_LEN`] bytes to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.reserve(HEADER_LEN);
        out.push(VERSION);
        out.push(self.ptype as u8);
        out.extend_from_slice(&self.stream_id.to_be_bytes());
        out.push(self.path_id);
        out.push(self.flags);
        out.extend_from_slice(&self.pkt_seq.to_be_bytes());
        out.extend_from_slice(&self.sym_idx.to_be_bytes());
        out.extend_from_slice(&self.win_len.to_be_bytes());
        out.extend_from_slice(&self.seed.to_be_bytes());
        out.extend_from_slice(&self.tx_us.to_be_bytes());
    }

    /// Parse a packet into its header and body (the bytes after the header).
    pub fn parse(buf: &[u8]) -> Result<(Header, &[u8]), WireError> {
        if buf.len() < HEADER_LEN {
            return Err(WireError::TooShort);
        }
        let mut r = Reader { buf };
        if r.u8()? != VERSION {
            return Err(WireError::BadVersion);
        }
        let ptype = PacketType::from_u8(r.u8()?).ok_or(WireError::BadType)?;
        let h = Header {
            ptype,
            stream_id: r.u16()?,
            path_id: r.u8()?,
            flags: r.u8()?,
            pkt_seq: r.u32()?,
            sym_idx: r.u32()?,
            win_len: r.u16()?,
            seed: r.u32()?,
            tx_us: r.u32()?,
        };
        Ok((h, &buf[HEADER_LEN..]))
    }
}

/// Receiver feedback body.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Feedback {
    /// Receiver holds every symbol < this (fountain: solved; ARQ: cumulative).
    pub decoded_upto: u32,
    /// Fountain: DoF still lacking in the window; ARQ: 0.
    pub dof_missing: u16,
    /// One past highest symbol index referenced so far.
    pub known_end: u32,
    /// Highest pkt_seq received on this path.
    pub highest_seq: u32,
    /// Total data packets received on this path (cumulative, wraps).
    pub recv_count: u32,
    /// Total data packets inferred lost from pkt_seq gaps (cumulative, wraps).
    pub lost_count: u32,
    /// tx_us of the packet with highest_seq.
    pub echo_tx_us: u32,
    /// Time between receiving that packet and sending this feedback.
    pub hold_us: u32,
    /// Receiver-measured arrival rate of data packets (bits/s, recent).
    pub delivery_bps: u64,
    /// Feedback sequence number.
    pub fb_seq: u32,
    /// ARQ only: up to 32 half-open ranges [a, b) of received symbols >= decoded_upto.
    pub sack: Vec<(u32, u32)>,
    /// Multipath only: per path (path_id, cumulative data packets received, tx_us of the newest
    /// packet received on it, µs since that packet arrived). Written as an optional trailer
    /// (n u8, then n x (u8, u32, u32, u32)) only when non-empty, so single-path feedback is
    /// byte-for-byte unchanged.
    pub paths: Vec<(u8, u32, u32, u32)>,
}

impl Feedback {
    /// Append the encoded body to `out`. Only the first [`MAX_SACK`] SACK ranges are written, so
    /// the output always parses.
    pub fn write(&self, out: &mut Vec<u8>) {
        let n = self.sack.len().min(MAX_SACK);
        out.reserve(FEEDBACK_FIXED_LEN + 8 * n);
        out.extend_from_slice(&self.decoded_upto.to_be_bytes());
        out.extend_from_slice(&self.dof_missing.to_be_bytes());
        out.extend_from_slice(&self.known_end.to_be_bytes());
        out.extend_from_slice(&self.highest_seq.to_be_bytes());
        out.extend_from_slice(&self.recv_count.to_be_bytes());
        out.extend_from_slice(&self.lost_count.to_be_bytes());
        out.extend_from_slice(&self.echo_tx_us.to_be_bytes());
        out.extend_from_slice(&self.hold_us.to_be_bytes());
        out.extend_from_slice(&self.delivery_bps.to_be_bytes());
        out.extend_from_slice(&self.fb_seq.to_be_bytes());
        out.push(n as u8);
        for &(a, b) in &self.sack[..n] {
            out.extend_from_slice(&a.to_be_bytes());
            out.extend_from_slice(&b.to_be_bytes());
        }
        if !self.paths.is_empty() {
            let m = self.paths.len().min(16);
            out.push(m as u8);
            for &(p, c, echo, hold) in &self.paths[..m] {
                out.push(p);
                out.extend_from_slice(&c.to_be_bytes());
                out.extend_from_slice(&echo.to_be_bytes());
                out.extend_from_slice(&hold.to_be_bytes());
            }
        }
    }

    /// Parse a Feedback body. Rejects truncated bodies (`TooShort`) and n_sack > 32 (`BadBody`).
    pub fn parse(body: &[u8]) -> Result<Feedback, WireError> {
        let mut r = Reader { buf: body };
        let mut fb = Feedback {
            decoded_upto: r.u32()?,
            dof_missing: r.u16()?,
            known_end: r.u32()?,
            highest_seq: r.u32()?,
            recv_count: r.u32()?,
            lost_count: r.u32()?,
            echo_tx_us: r.u32()?,
            hold_us: r.u32()?,
            delivery_bps: r.u64()?,
            fb_seq: r.u32()?,
            sack: Vec::new(),
            paths: Vec::new(),
        };
        let n = r.u8()? as usize;
        if n > MAX_SACK {
            return Err(WireError::BadBody);
        }
        if r.buf.len() < 8 * n {
            return Err(WireError::TooShort);
        }
        fb.sack.reserve_exact(n);
        for _ in 0..n {
            let a = r.u32()?;
            let b = r.u32()?;
            fb.sack.push((a, b));
        }
        if !r.buf.is_empty() {
            let m = r.u8()? as usize;
            if m > 16 { return Err(WireError::BadBody); }
            for _ in 0..m {
                let p = r.u8()?;
                let c = r.u32()?;
                let echo = r.u32()?;
                let hold = r.u32()?;
                fb.paths.push((p, c, echo, hold));
            }
        }
        Ok(fb)
    }
}

/// Control message kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlKind {
    /// Stream announcement.
    Hello = 0,
    /// Sender finished pushing symbols.
    Fin = 1,
    /// Receiver acknowledges Fin.
    FinAck = 2,
    /// Keepalive.
    Keepalive = 3,
}

impl CtrlKind {
    /// Decode a kind byte.
    pub fn from_u8(b: u8) -> Option<CtrlKind> {
        Some(match b {
            0 => CtrlKind::Hello,
            1 => CtrlKind::Fin,
            2 => CtrlKind::FinAck,
            3 => CtrlKind::Keepalive,
            _ => return None,
        })
    }
}

/// Control message body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ctrl {
    /// Message kind.
    pub kind: CtrlKind,
    /// Symbol size of the stream.
    pub symbol_size: u16,
    /// Total symbols in the stream (for Fin: number of symbols pushed).
    pub total_symbols: u32,
    /// 0 = fountain, 1 = ARQ (other values are passed through unchanged).
    pub mode: u8,
}

impl Ctrl {
    /// Append the 8-byte body: kind u8 | symbol_size u16 | total_symbols u32 | mode u8.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.reserve(CTRL_LEN);
        out.push(self.kind as u8);
        out.extend_from_slice(&self.symbol_size.to_be_bytes());
        out.extend_from_slice(&self.total_symbols.to_be_bytes());
        out.push(self.mode);
    }

    /// Parse a Ctrl body. Unknown kinds are `BadBody`; truncated bodies are `TooShort`.
    pub fn parse(body: &[u8]) -> Result<Ctrl, WireError> {
        let mut r = Reader { buf: body };
        let kind_byte = r.u8()?;
        let symbol_size = r.u16()?;
        let total_symbols = r.u32()?;
        let mode = r.u8()?;
        let kind = CtrlKind::from_u8(kind_byte).ok_or(WireError::BadBody)?;
        Ok(Ctrl { kind, symbol_size, total_symbols, mode })
    }
}

#[cfg(test)]
mod multipath_wire_tests {
    use super::*;
    #[test]
    fn paths_trailer_roundtrip_and_absent_when_empty() {
        let mut fb = Feedback { decoded_upto: 5, sack: vec![(7, 9)], ..Default::default() };
        let mut plain = Vec::new();
        fb.write(&mut plain);
        assert_eq!(Feedback::parse(&plain).unwrap(), fb);
        fb.paths = vec![(0, 100, 7, 1), (1, 42, 9, 2)];
        let mut out = Vec::new();
        fb.write(&mut out);
        assert_eq!(out.len(), plain.len() + 1 + 2 * 13);
        assert_eq!(Feedback::parse(&out).unwrap(), fb);
        assert!(Feedback::parse(&out[..out.len() - 2]).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0 >> 11
        }
    }

    #[test]
    fn header_round_trip_and_layout() {
        let h = Header {
            ptype: PacketType::Repair,
            stream_id: 0x0102,
            path_id: 3,
            flags: flags::TAIL | flags::LAST,
            pkt_seq: 0x0405_0607,
            sym_idx: 0x0809_0A0B,
            win_len: 0x0C0D,
            seed: 0x0E0F_1011,
            tx_us: 0x1213_1415,
        };
        let mut buf = Vec::new();
        h.write(&mut buf);
        assert_eq!(buf.len(), HEADER_LEN);
        assert_eq!(
            buf,
            [1, 1, 1, 2, 3, 9, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21]
        );
        buf.extend_from_slice(b"body");
        let (h2, body) = Header::parse(&buf).unwrap();
        assert_eq!(h2, h);
        assert_eq!(body, b"body");
    }

    #[test]
    fn header_errors() {
        let mut buf = Vec::new();
        Header::default().write(&mut buf);
        assert_eq!(Header::parse(&buf[..23]), Err(WireError::TooShort));
        let mut bad = buf.clone();
        bad[0] = 2;
        assert_eq!(Header::parse(&bad), Err(WireError::BadVersion));
        let mut bad = buf.clone();
        bad[1] = 5;
        assert_eq!(Header::parse(&bad), Err(WireError::BadType));
        for t in 0..5u8 {
            let mut ok = buf.clone();
            ok[1] = t;
            assert_eq!(Header::parse(&ok).unwrap().0.ptype as u8, t);
        }
    }

    fn sample_feedback(n_sack: usize) -> Feedback {
        Feedback {
            decoded_upto: 1,
            dof_missing: 2,
            known_end: 3,
            highest_seq: 4,
            recv_count: 5,
            lost_count: 6,
            echo_tx_us: 7,
            hold_us: 8,
            delivery_bps: 0x0102_0304_0506_0708,
            fb_seq: 10,
            sack: (0..n_sack as u32).map(|i| (i * 10, i * 10 + 5)).collect(),
            paths: Vec::new(),
        }
    }

    #[test]
    fn feedback_round_trip() {
        for n in [0usize, 1, 5, 32] {
            let fb = sample_feedback(n);
            let mut buf = Vec::new();
            fb.write(&mut buf);
            assert_eq!(buf.len(), FEEDBACK_FIXED_LEN + 8 * n);
            assert_eq!(Feedback::parse(&buf).unwrap(), fb);
            // Every truncation is rejected.
            for cut in 0..buf.len() {
                assert_eq!(Feedback::parse(&buf[..cut]), Err(WireError::TooShort), "cut {cut}");
            }
        }
    }

    #[test]
    fn feedback_rejects_too_many_sacks() {
        let fb = sample_feedback(32);
        let mut buf = Vec::new();
        fb.write(&mut buf);
        buf[FEEDBACK_FIXED_LEN - 1] = 33;
        buf.extend_from_slice(&[0; 8]);
        assert_eq!(Feedback::parse(&buf), Err(WireError::BadBody));
        // Writing more than 32 ranges truncates to 32 so the result still parses.
        let big = sample_feedback(40);
        let mut buf = Vec::new();
        big.write(&mut buf);
        let parsed = Feedback::parse(&buf).unwrap();
        assert_eq!(parsed.sack.len(), 32);
        assert_eq!(parsed.sack[..], big.sack[..32]);
    }

    #[test]
    fn ctrl_round_trip() {
        for kind in [CtrlKind::Hello, CtrlKind::Fin, CtrlKind::FinAck, CtrlKind::Keepalive] {
            let c = Ctrl { kind, symbol_size: 1200, total_symbols: 0xDEAD_BEEF, mode: 1 };
            let mut buf = Vec::new();
            c.write(&mut buf);
            assert_eq!(buf.len(), CTRL_LEN);
            assert_eq!(Ctrl::parse(&buf).unwrap(), c);
            for cut in 0..buf.len() {
                assert_eq!(Ctrl::parse(&buf[..cut]), Err(WireError::TooShort));
            }
            buf[0] = 4;
            assert_eq!(Ctrl::parse(&buf), Err(WireError::BadBody));
        }
    }

    /// Full packets (header + body) round-trip through Header::parse then the body parser.
    #[test]
    fn full_packet_round_trip() {
        let mut pkt = Vec::new();
        Header { ptype: PacketType::Feedback, ..Default::default() }.write(&mut pkt);
        let fb = sample_feedback(3);
        fb.write(&mut pkt);
        let (h, body) = Header::parse(&pkt).unwrap();
        assert_eq!(h.ptype, PacketType::Feedback);
        assert_eq!(Feedback::parse(body).unwrap(), fb);
    }

    #[test]
    fn fuzz_parsers_never_panic() {
        let mut rng = Lcg(0xF00D);
        let mut buf = Vec::with_capacity(400);
        let mut ok_headers = 0u32;
        for i in 0..200_000u32 {
            let len = (rng.next() % 320) as usize;
            buf.clear();
            for _ in 0..len {
                buf.push(rng.next() as u8);
            }
            // Bias some inputs toward valid prefixes so the deeper paths are exercised.
            if i % 4 == 0 && len > 1 {
                buf[0] = VERSION;
                buf[1] = (rng.next() % 6) as u8;
            }
            if i % 8 == 1 && len > FEEDBACK_FIXED_LEN {
                buf[FEEDBACK_FIXED_LEN - 1] = (rng.next() % 40) as u8;
            }
            if let Ok((_, body)) = Header::parse(&buf) {
                ok_headers += 1;
                let _ = Feedback::parse(body);
                let _ = Ctrl::parse(body);
            }
            let _ = Feedback::parse(&buf);
            let _ = Ctrl::parse(&buf);
        }
        assert!(ok_headers > 1000);
    }
}
