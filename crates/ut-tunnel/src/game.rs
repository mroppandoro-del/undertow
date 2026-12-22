//! Game mode: UDP datagrams (games, voice, video calls) through the tunnel, built for lag, not
//! for throughput.
//!
//! Every datagram frame also carries backup copies of the datagrams sent 1, 3 and 6 packets
//! earlier, so a lost packet is rebuilt from the next ones with no round trip and no waiting
//! (a resend would cost a full round trip, which is a lag spike). With several routes, every
//! frame goes over all of them and the first copy to arrive wins. Delivery is immediate and
//! unordered, like UDP itself: duplicates are dropped, nothing waits for anything.
//!
//! Inner frame: `0xD6 | ver u8 | flow u16 | path u8 | n u8 | n x entry`,
//! entry: `seq u32 | addr_len u8 | addr (SOCKS form: ATYP, address, port) | len u16 | data`.
//! The first entry is the new datagram, the rest are backups.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

pub const MAGIC: u8 = 0xD6;
/// Backups ride along this many datagrams later: 1 catches single losses at once, 3 and 6 survive
/// bursts (measured: 5% bursty loss each way, 8.3% of round trips lost plain, 2.1% with [1,3],
/// 0.4% with [1,3,6], 0 with two routes). Game updates are small, so the extra copies are cheap.
pub const BACKUP_OFFSETS: [u32; 3] = [1, 3, 6];
const MAX_FRAME: usize = 1350;

/// How a flow protects what it sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protect {
    /// Every frame carries full copies of earlier datagrams: instant, but ~4x the bytes. Best
    /// for small, low-rate traffic (game inputs and state updates, voice).
    Copies,
    /// Each datagram goes once, plus a few repair packets that can rebuild any of the last few
    /// dozen datagrams. Extra bytes follow the measured loss (~5-30%). Best for video streams
    /// (cloud gaming, video calls).
    Coded,
}

/// Send rate above which a flow switches to coded protection, and below which it goes back.
const CODED_ABOVE_BPS: f64 = 1_500_000.0;
const COPIES_BELOW_BPS: f64 = 750_000.0;
/// Datagrams a repair can reach back over, and that the receiver keeps for decoding.
const SPAN_MAX: usize = 128;
const RX_KEEP: u32 = 512;
/// Loss reports go back this often while datagrams are arriving.
const REPORT_EVERY_US: u64 = 100_000;
/// A pause this long after the last datagram sends a final repair, so the tail is covered too.
const TAIL_US: u64 = 4_000;

/// One pending equation: sum of coefs[i] * symbol(seqs[i]) == data (known symbols removed).
struct Eq { seqs: Vec<u32>, coefs: Vec<u8>, data: Vec<u8> }

/// Counters for one flow, both directions.
#[derive(Default, Clone, Debug)]
pub struct FlowStats {
    pub sent: u64,
    pub repairs_sent: u64,
    pub delivered: u64,
    /// Datagrams that were lost and rebuilt (from copies or from repairs).
    pub recovered: u64,
}

/// A datagram flow's sending and receiving state (one per SOCKS UDP association).
pub struct Flow {
    next_seq: u32,
    /// Recently sent datagrams: (seq, symbol) where symbol = `addr_len | addr | len u16 | data`.
    hist: VecDeque<(u32, Vec<u8>)>,
    seen: Seen,
    pub last_active: u64,
    pub stats: FlowStats,
    // sending side
    mode: Protect,
    auto: bool,
    rate_t0: u64,
    rate_bytes: u64,
    rate_bps: f64,
    peer_loss: f64,
    since_repair: u32,
    seed: u32,
    last_send: u64,
    last_big: Option<u64>,
    // receiving side
    got: std::collections::BTreeMap<u32, Vec<u8>>,
    eqs: Vec<Eq>,
    rx_top: Option<u32>,
    firsts: Seen,
    period_first: u32,
    period_from: Option<u32>,
    period_got: u32,
    last_report: u64,
    pending_report: bool,
}

/// Encode one datagram as a symbol.
fn symbol(addr: &[u8], data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(3 + addr.len() + data.len());
    v.push(addr.len() as u8);
    v.extend_from_slice(addr);
    v.extend_from_slice(&(data.len() as u16).to_be_bytes());
    v.extend_from_slice(data);
    v
}

/// Decode a (possibly zero-padded) symbol back into (addr, data).
fn unsymbol(sym: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let al = *sym.first()? as usize;
    let addr = sym.get(1..1 + al)?;
    let lb = sym.get(1 + al..3 + al)?;
    let dl = u16::from_be_bytes([lb[0], lb[1]]) as usize;
    let data = sym.get(3 + al..3 + al + dl)?;
    Some((addr.to_vec(), data.to_vec()))
}

fn header(version: u8, flow: u16) -> Vec<u8> {
    let mut out = vec![MAGIC, version];
    out.extend_from_slice(&flow.to_be_bytes());
    out.push(0); // path, stamped when sent
    out
}

impl Flow {
    pub fn new(now: u64) -> Self {
        Flow {
            next_seq: 0, hist: VecDeque::new(), seen: Seen::default(), last_active: now, stats: FlowStats::default(),
            mode: Protect::Copies, auto: true, rate_t0: now, rate_bytes: 0, rate_bps: 0.0, peer_loss: 0.03, // assume some loss until the first report
            since_repair: 0, seed: 0x5eed, last_send: now, last_big: None,
            got: Default::default(), eqs: Vec::new(), rx_top: None, firsts: Seen::default(),
            period_first: 0, period_from: None, period_got: 0, last_report: now, pending_report: false,
        }
    }

    /// Pin the protection (otherwise it follows the send rate).
    pub fn set_protect(&mut self, p: Protect) { self.mode = p; self.auto = false; }
    pub fn protect(&self) -> Protect { self.mode }
    /// Loss the other side last reported seeing (before recovery).
    pub fn peer_loss(&self) -> f64 { self.peer_loss }

    /// Repairs per datagram for the reported loss: enough to cover bursts, never below 5%.
    fn repair_ratio(&self) -> f64 { (0.04 + 2.5 * self.peer_loss).clamp(0.05, 0.5) }

    fn track_rate(&mut self, now: u64, bytes: usize) {
        self.rate_bytes += bytes as u64;
        let dt = now.saturating_sub(self.rate_t0);
        if dt >= 250_000 {
            let r = self.rate_bytes as f64 * 8e6 / dt as f64;
            self.rate_bps = if self.rate_bps == 0.0 { r } else { 0.5 * self.rate_bps + 0.5 * r };
            self.rate_t0 = now;
            self.rate_bytes = 0;
            if self.auto {
                if self.mode == Protect::Copies && self.rate_bps > CODED_ABOVE_BPS { self.mode = Protect::Coded; }
                else if self.mode == Protect::Coded && self.rate_bps < COPIES_BELOW_BPS && self.last_big.map_or(true, |t| now.saturating_sub(t) > 1_000_000) { self.mode = Protect::Copies; }
            }
        }
    }

    /// Frames to send for a new datagram: the datagram itself (with copies of earlier ones in
    /// copies mode), and in coded mode sometimes a repair too.
    pub fn frame(&mut self, flow: u16, addr: &[u8], data: &[u8]) -> Vec<Vec<u8>> {
        self.frame_at(now_us(), flow, addr, data)
    }

    pub fn frame_at(&mut self, now: u64, flow: u16, addr: &[u8], data: &[u8]) -> Vec<Vec<u8>> {
        self.track_rate(now, data.len());
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        let sym = symbol(addr, data);
        // A datagram too big to carry copies of its neighbours goes coded at once.
        if 2 * (sym.len() + 4) + 6 > MAX_FRAME {
            self.last_big = Some(now);
            if self.auto { self.mode = Protect::Coded; }
        }
        let mut out = header(1, flow);
        out.push(0); // entry count, filled below
        let mut n = 0u8;
        let mut push = |out: &mut Vec<u8>, s: u32, sym: &[u8]| -> bool {
            if out.len() + 4 + sym.len() > MAX_FRAME && n > 0 { return false; }
            out.extend_from_slice(&s.to_be_bytes());
            out.extend_from_slice(sym);
            n += 1;
            true
        };
        push(&mut out, seq, &sym);
        if self.mode == Protect::Copies {
            for off in BACKUP_OFFSETS {
                if let Some((s, b)) = self.hist.iter().find(|h| h.0 == seq.wrapping_sub(off)) { push(&mut out, *s, b); }
            }
        }
        out[5] = n;
        self.hist.push_back((seq, sym));
        while self.hist.len() > SPAN_MAX { self.hist.pop_front(); }
        self.stats.sent += 1;
        self.last_send = now;
        let mut frames = vec![out];
        if self.mode == Protect::Coded {
            self.since_repair += 1;
            let every = (1.0 / self.repair_ratio()).round().max(1.0) as u32;
            if self.since_repair >= every {
                if let Some(r) = self.repair(flow, every) { frames.push(r); }
            }
            // Heavy loss: more than one repair per datagram is never needed; ratio caps at 0.5.
        }
        frames
    }

    /// A repair over the last few dozen datagrams (12 repair intervals, so a burst is covered by
    /// many repairs and elimination across them rebuilds it).
    fn repair(&mut self, flow: u16, every: u32) -> Option<Vec<u8>> {
        let span = ((12 * every) as usize).clamp(32, SPAN_MAX).min(self.hist.len());
        if span == 0 { return None; }
        self.since_repair = 0;
        let first = self.hist.len() - span;
        let start = self.hist[first].0;
        let maxlen = self.hist.range(first..).map(|h| h.1.len()).max().unwrap_or(0);
        self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let mut coefs = Vec::new();
        ut_core::rng::repair_coeffs(self.seed, start, span as u16, &mut coefs);
        let mut coded = vec![0u8; maxlen];
        let mut padded = vec![0u8; maxlen];
        for (k, (_, sym)) in self.hist.range(first..).enumerate() {
            padded[..sym.len()].copy_from_slice(sym);
            padded[sym.len()..].fill(0);
            ut_core::gf256::mul_add_row(&mut coded, &padded, coefs[k]);
        }
        let mut out = header(2, flow);
        out.extend_from_slice(&start.to_be_bytes());
        out.push(span as u8);
        out.extend_from_slice(&self.seed.to_be_bytes());
        out.extend_from_slice(&coded);
        self.stats.repairs_sent += 1;
        Some(out)
    }

    /// Timed frames: a loss report for the other side, and a final repair after a pause.
    pub fn poll(&mut self, flow: u16, now: u64) -> Option<Vec<u8>> {
        if self.mode == Protect::Coded && self.since_repair > 0 && now.saturating_sub(self.last_send) >= TAIL_US {
            let every = (1.0 / self.repair_ratio()).round().max(1.0) as u32;
            return self.repair(flow, every);
        }
        if self.pending_report && now.saturating_sub(self.last_report) >= REPORT_EVERY_US {
            self.last_report = now;
            self.pending_report = false;
            let span = self.period_from.map(|f| self.period_first.wrapping_sub(f).wrapping_add(1)).unwrap_or(0);
            let loss = if span >= 10 { 1.0 - (self.period_got as f64 / span as f64).min(1.0) } else { return None };
            self.period_from = Some(self.period_first.wrapping_add(1)); // a gap between periods counts too
            self.period_got = 0;
            let mut out = header(3, flow);
            out.extend_from_slice(&((loss * 10_000.0) as u16).to_be_bytes());
            return Some(out);
        }
        None
    }

    /// Parse a received frame; returns the datagrams not delivered before, as (addr, data).
    pub fn receive(&mut self, frame: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out = Vec::new();
        if frame.len() < 5 || frame[0] != MAGIC { return out; }
        match frame[1] {
            1 => self.receive_data(frame, &mut out),
            2 => self.receive_repair(frame, &mut out),
            3 => {
                if let Some(b) = frame.get(5..7) {
                    let l = u16::from_be_bytes([b[0], b[1]]) as f64 / 10_000.0;
                    // Rise fast, fall slowly: bursts come back.
                    self.peer_loss = if l > self.peer_loss { l } else { 0.8 * self.peer_loss + 0.2 * l };
                }
            }
            _ => {}
        }
        out
    }

    fn receive_data(&mut self, frame: &[u8], out: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        if frame.len() < 6 { return; }
        let n = frame[5];
        let mut p = 6usize;
        for k in 0..n {
            let Some(seq) = frame.get(p..p + 4) else { break };
            let seq = u32::from_be_bytes(seq.try_into().unwrap());
            let s0 = p + 4;
            let Some(&al) = frame.get(s0) else { break };
            let Some(lb) = frame.get(s0 + 1 + al as usize..s0 + 3 + al as usize) else { break };
            let end = s0 + 3 + al as usize + u16::from_be_bytes([lb[0], lb[1]]) as usize;
            let Some(sym) = frame.get(s0..end) else { break };
            p = end;
            if k == 0 { self.count_first(seq); }
            else if !self.got.contains_key(&seq) && self.seen_before_top(seq) { self.stats.recovered += 1; }
            self.learn(seq, sym.to_vec(), out);
        }
        self.solve(out);
    }

    /// Loss accounting: the first entry of each data frame is that datagram's own transmission.
    fn count_first(&mut self, seq: u32) {
        if !self.firsts.first_time(seq) { return; }
        self.pending_report = true;
        let from = *self.period_from.get_or_insert(seq);
        if seq.wrapping_sub(from) >= 0x8000_0000 { return; } // older than this period
        if self.period_got == 0 || seq.wrapping_sub(self.period_first) < 0x8000_0000 { self.period_first = seq; }
        self.period_got += 1;
    }

    /// Whether `seq` is older than the newest datagram seen (so it was missed, not just early).
    fn seen_before_top(&self, seq: u32) -> bool {
        self.rx_top.is_some_and(|t| t.wrapping_sub(seq).wrapping_sub(1) < 0x8000_0000)
    }

    /// A datagram's symbol is now known: keep it for decoding, deliver it if new.
    fn learn(&mut self, seq: u32, sym: Vec<u8>, out: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        let top = match self.rx_top { Some(t) if t.wrapping_sub(seq) < 0x8000_0000 => t, _ => { self.rx_top = Some(seq); seq } };
        if top.wrapping_sub(seq) >= RX_KEEP { return; }
        if self.seen.first_time(seq) {
            if let Some(d) = unsymbol(&sym) { out.push(d); self.stats.delivered += 1; }
        }
        if !self.got.contains_key(&seq) {
            self.got.insert(seq, sym);
            while let Some((&k, _)) = self.got.iter().next() {
                if k.saturating_add(RX_KEEP) <= top { self.got.remove(&k); } else { break; }
            }
        }
    }

    fn receive_repair(&mut self, frame: &[u8], out: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        let Some(h) = frame.get(5..14) else { return };
        let start = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let span = h[4] as u16;
        let seed = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
        let mut data = frame[14..].to_vec();
        if span == 0 || data.is_empty() { return; }
        let mut coefs = Vec::new();
        ut_core::rng::repair_coeffs(seed, start, span, &mut coefs);
        let (mut seqs, mut cs) = (Vec::new(), Vec::new());
        let top = self.rx_top.unwrap_or(start);
        for k in 0..span as u32 {
            let s = start.wrapping_add(k);
            if let Some(sym) = self.got.get(&s) {
                let n = sym.len().min(data.len());
                ut_core::gf256::mul_add_row(&mut data[..n], &sym[..n], coefs[k as usize]);
            } else {
                if top.wrapping_sub(s) >= RX_KEEP && top.wrapping_sub(s) < 0x8000_0000 { return; } // too old to place
                seqs.push(s);
                cs.push(coefs[k as usize]);
            }
        }
        // Also counts as "newest seen", so missing datagrams before it register as lost.
        let last = start.wrapping_add(span as u32 - 1);
        if self.rx_top.map_or(true, |t| last.wrapping_sub(t).wrapping_sub(1) < 0x8000_0000) { self.rx_top = Some(last); }
        if seqs.is_empty() { return; }
        self.eqs.push(Eq { seqs, coefs: cs, data });
        if self.eqs.len() > 96 { self.eqs.remove(0); }
        self.solve(out);
    }

    /// Gaussian elimination over the pending equations; every datagram that becomes known is
    /// delivered at once, whatever its position (nothing waits for older losses).
    fn solve(&mut self, out: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        if self.eqs.is_empty() { return; }
        loop {
            // 1. Substitute what is known; drop empty and too-old equations.
            let top = self.rx_top.unwrap_or(0);
            let got = &self.got;
            self.eqs.retain_mut(|e| {
                let mut i = 0;
                while i < e.seqs.len() {
                    if let Some(sym) = got.get(&e.seqs[i]) {
                        let n = sym.len().min(e.data.len());
                        ut_core::gf256::mul_add_row(&mut e.data[..n], &sym[..n], e.coefs[i]);
                        e.seqs.swap_remove(i);
                        e.coefs.swap_remove(i);
                    } else { i += 1; }
                }
                !e.seqs.is_empty() && e.seqs.iter().all(|&s| top.wrapping_sub(s) < RX_KEEP || s.wrapping_sub(top) < 0x8000_0000)
            });
            // 2. Any equation with one unknown solves it.
            if let Some(i) = self.eqs.iter().position(|e| e.seqs.len() == 1) {
                let e = self.eqs.swap_remove(i);
                let mut sym = e.data;
                ut_core::gf256::scale_row(&mut sym, ut_core::gf256::inv(e.coefs[0]));
                self.stats.recovered += 1;
                self.learn(e.seqs[0], sym, out);
                continue;
            }
            // 3. Otherwise eliminate across equations; stop when that yields nothing new.
            if !self.eliminate() { break; }
        }
    }

    /// One elimination pass (to reduced row echelon form). True if some row got down to a
    /// single unknown.
    fn eliminate(&mut self) -> bool {
        if self.eqs.len() < 2 { return false; }
        let mut cols: Vec<u32> = self.eqs.iter().flat_map(|e| e.seqs.iter().copied()).collect();
        cols.sort_unstable();
        cols.dedup();
        if self.eqs.len() < 2 || cols.len() > 256 { return false; }
        let w = self.eqs.iter().map(|e| e.data.len()).max().unwrap_or(0);
        let mut m: Vec<(Vec<u8>, Vec<u8>)> = self.eqs.iter().map(|e| {
            let mut row = vec![0u8; cols.len()];
            for (s, c) in e.seqs.iter().zip(&e.coefs) { row[cols.binary_search(s).unwrap()] = *c; }
            let mut d = e.data.clone(); d.resize(w, 0);
            (row, d)
        }).collect();
        let mut r = 0;
        for c in 0..cols.len() {
            let Some(p) = (r..m.len()).find(|&i| m[i].0[c] != 0) else { continue };
            m.swap(r, p);
            let inv = ut_core::gf256::inv(m[r].0[c]);
            ut_core::gf256::scale_row(&mut m[r].0, inv);
            ut_core::gf256::scale_row(&mut m[r].1, inv);
            let (pr, pd) = (m[r].0.clone(), m[r].1.clone());
            for i in 0..m.len() {
                let f = m[i].0[c];
                if i != r && f != 0 {
                    ut_core::gf256::mul_add_row(&mut m[i].0, &pr, f);
                    ut_core::gf256::mul_add_row(&mut m[i].1, &pd, f);
                }
            }
            r += 1;
            if r == m.len() { break; }
        }
        let rows: Vec<Eq> = m.into_iter().filter_map(|(row, data)| {
            let (seqs, coefs): (Vec<u32>, Vec<u8>) = row.iter().enumerate().filter(|(_, &c)| c != 0).map(|(i, &c)| (cols[i], c)).unzip();
            (!seqs.is_empty()).then_some(Eq { seqs, coefs, data })
        }).collect();
        let single = rows.iter().any(|e| e.seqs.len() == 1);
        self.eqs = rows;
        single
    }
}

fn now_us() -> u64 { ut_core::clock::now_us() }

/// Flow id and path of a frame.
pub fn frame_ids(frame: &[u8]) -> Option<(u16, u8)> {
    if frame.len() < 6 || frame[0] != MAGIC { return None; }
    Some((u16::from_be_bytes([frame[2], frame[3]]), frame[4]))
}

/// Duplicate filter over a sliding window of 4096 sequence numbers.
#[derive(Default)]
struct Seen { top: u32, any: bool, bits: Vec<u64> }
impl Seen {
    fn first_time(&mut self, s: u32) -> bool {
        if self.bits.is_empty() { self.bits = vec![0; 64]; }
        let idx = |x: u32| ((x % 4096) / 64) as usize;
        let bit = |x: u32| 1u64 << (x % 64);
        if !self.any { self.any = true; self.top = s; }
        let ahead = s.wrapping_sub(self.top);
        if ahead != 0 && ahead < 0x8000_0000 {
            let clear = ahead.min(4096);
            for k in 1..=clear { let x = self.top.wrapping_add(k); self.bits[idx(x)] &= !bit(x); }
            self.top = s;
        } else if self.top.wrapping_sub(s) >= 4096 && ahead != 0 {
            return false; // too old
        }
        if self.bits[idx(s)] & bit(s) != 0 { return false; }
        self.bits[idx(s)] |= bit(s);
        true
    }
}

/// SOCKS-form address (ATYP + address + port) for a socket address.
pub fn addr_bytes(a: SocketAddr) -> Vec<u8> {
    let mut v = Vec::with_capacity(19);
    match a.ip() {
        IpAddr::V4(ip) => { v.push(1); v.extend_from_slice(&ip.octets()); }
        IpAddr::V6(ip) => { v.push(4); v.extend_from_slice(&ip.octets()); }
    }
    v.extend_from_slice(&a.port().to_be_bytes());
    v
}

/// Length of a SOCKS-form address at the start of `b`, if well formed.
pub fn addr_len(b: &[u8]) -> Option<usize> {
    let n = match *b.first()? { 1 => 1 + 4 + 2, 4 => 1 + 16 + 2, 3 => 1 + 1 + *b.get(1)? as usize + 2, _ => return None };
    if b.len() >= n { Some(n) } else { None }
}

/// Resolve a SOCKS-form address (domain names via the system resolver).
pub fn resolve(b: &[u8]) -> Option<SocketAddr> {
    let n = addr_len(b)?;
    let port = u16::from_be_bytes([b[n - 2], b[n - 1]]);
    match b[0] {
        1 => Some(SocketAddr::new(IpAddr::from(<[u8; 4]>::try_from(&b[1..5]).ok()?), port)),
        4 => Some(SocketAddr::new(IpAddr::from(<[u8; 16]>::try_from(&b[1..17]).ok()?), port)),
        3 => { let host = std::str::from_utf8(&b[2..2 + b[1] as usize]).ok()?; (host, port).to_socket_addrs().ok()?.next() }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backups_rebuild_lost_datagrams() {
        let (mut tx, mut rx) = (Flow::new(0), Flow::new(0));
        let addr = addr_bytes("1.2.3.4:5".parse().unwrap());
        let frames: Vec<Vec<u8>> = (0..10u8).map(|i| tx.frame(7, &addr, &[i; 40]).remove(0)).collect();
        let mut got = Vec::new();
        for (i, f) in frames.iter().enumerate() {
            if i == 4 || i == 5 { continue; } // two frames lost in a row
            for (_, d) in rx.receive(f) { got.push(d[0]); }
        }
        got.sort();
        assert_eq!(got, (0..10).collect::<Vec<u8>>(), "every datagram, including the lost ones, must arrive exactly once");
    }
    #[test]
    fn duplicates_over_two_routes_are_dropped() {
        let (mut tx, mut rx) = (Flow::new(0), Flow::new(0));
        let addr = addr_bytes("[::1]:9".parse().unwrap());
        let f = tx.frame(1, &addr, b"hello").remove(0);
        assert_eq!(rx.receive(&f).len(), 1);
        assert_eq!(rx.receive(&f).len(), 0);
        assert_eq!(resolve(&addr), Some("[::1]:9".parse().unwrap()));
        assert!(rx.receive(&f[..f.len() - 3]).is_empty()); // truncated: ignored, no panic
    }

    /// Bursty loss (Gilbert model) with mean burst `burst`, deterministic.
    struct Lossy { rng: u64, bad: bool, loss: f64, burst: f64 }
    impl Lossy {
        fn drop(&mut self) -> bool {
            self.rng ^= self.rng << 13; self.rng ^= self.rng >> 7; self.rng ^= self.rng << 17;
            let u = (self.rng >> 11) as f64 / (1u64 << 53) as f64;
            let leave = 1.0 / self.burst;
            let enter = self.loss * leave / (1.0 - self.loss);
            self.bad = if self.bad { u >= leave } else { u < enter };
            self.bad
        }
    }

    /// Sends `n` datagrams of `size` bytes at `gap_us` through a lossy link both ways (reports
    /// return over the reverse link). Returns (share still lost for the app, wire bytes / payload).
    fn run(protect: Option<Protect>, n: u32, size: usize, gap_us: u64, loss: f64, burst: f64) -> (f64, f64, FlowStats) {
        let (mut tx, mut rx) = (Flow::new(0), Flow::new(0));
        if let Some(p) = protect { tx.set_protect(p); }
        let mut fwd = Lossy { rng: 0x9e3779b97f4a7c15, bad: false, loss, burst };
        let mut rev = Lossy { rng: 0x1234567, bad: false, loss, burst };
        let addr = addr_bytes("10.0.0.1:3478".parse().unwrap());
        let mut got = std::collections::HashSet::new();
        let mut wire = 0usize;
        let deliver = |f: &[u8], rx: &mut Flow, got: &mut std::collections::HashSet<u32>| for (_, d) in rx.receive(f) { got.insert(u32::from_be_bytes([d[0], d[1], d[2], d[3]])); };
        let mut now = 0u64;
        for i in 0..n {
            now += gap_us;
            let mut d = i.to_be_bytes().to_vec(); d.resize(size, 0x55);
            for f in tx.frame_at(now, 1, &addr, &d) { wire += f.len(); if !fwd.drop() { deliver(&f, &mut rx, &mut got); } }
            while let Some(f) = tx.poll(1, now) { wire += f.len(); if !fwd.drop() { deliver(&f, &mut rx, &mut got); } }
            while let Some(f) = rx.poll(1, now) { if !rev.drop() { tx.receive(&f); } }
        }
        now += 10_000;
        while let Some(f) = tx.poll(1, now) { wire += f.len(); if !fwd.drop() { deliver(&f, &mut rx, &mut got); } }
        let lost = 1.0 - got.len() as f64 / n as f64;
        if std::env::var_os("UT_DEBUG").is_some() {
            let missing: Vec<u32> = (0..n).filter(|i| !got.contains(i)).collect();
            let bad = got.iter().filter(|&&g| g >= n).count();
            println!("debug: repairs {} peer_loss {:.3} eqs left {} garbage {} missing {:?}", tx.stats.repairs_sent, tx.peer_loss, rx.eqs.len(), bad, &missing[..missing.len().min(60)]);
        }
        (lost, wire as f64 / (n as usize * size) as f64, rx.stats.clone())
    }

    #[test]
    fn coded_mode_hides_bursty_loss_cheaply() {
        // ~20 Mbit/s of 1200-byte packets (a cloud-gaming video stream), 5% loss in bursts.
        let (plain, _, _) = run(Some(Protect::Coded), 1, 1200, 500, 0.0, 1.0); let _ = plain;
        let (lost_c, cost_c, st) = run(Some(Protect::Coded), 6000, 1200, 500, 0.05, 2.0);
        let (lost_k, cost_k, _) = run(Some(Protect::Copies), 6000, 1200, 500, 0.05, 2.0);
        println!("video stream, 5% bursty loss: coded lost {:.3}% at {:.2}x bytes, copies lost {:.3}% at {:.2}x bytes (recovered {})", lost_c * 100.0, cost_c, lost_k * 100.0, cost_k, st.recovered);
        assert!(lost_c < 0.005, "coded should rebuild almost everything ({lost_c})");
        assert!(cost_c < 1.35, "coded should cost a fraction of copies ({cost_c})");
        assert!(lost_k > 0.03, "full-size video packets leave no room for copies");
    }

    #[test]
    fn coded_mode_is_cheap_on_a_clean_link() {
        let (lost, cost, _) = run(Some(Protect::Coded), 4000, 1200, 500, 0.0, 1.0);
        assert_eq!(lost, 0.0);
        assert!(cost < 1.10, "clean link: about 5% extra ({cost})");
    }

    #[test]
    fn switches_to_coded_when_the_stream_is_big() {
        let mut f = Flow::new(0);
        let addr = addr_bytes("1.1.1.1:1".parse().unwrap());
        let mut now = 0;
        for _ in 0..200 { now += 16_000; f.frame_at(now, 1, &addr, &[0; 100]); } // 50 kbit/s: game inputs
        assert_eq!(f.protect(), Protect::Copies);
        for _ in 0..2000 { now += 500; f.frame_at(now, 1, &addr, &[0; 400]); } // 6 Mbit/s of mid-size packets
        assert_eq!(f.protect(), Protect::Coded);
        let mut g = Flow::new(0);
        g.frame_at(1, 1, &addr, &[0; 1200]); // one full-size packet: copies can't fit, coded at once
        assert_eq!(g.protect(), Protect::Coded);
    }
}
