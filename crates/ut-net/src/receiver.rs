//! The receiving side (fountain or ARQ), sans-I/O.
//!
//! Fountain: every source or repair packet goes into the RLNC decoder; solved symbols come out in
//! order. ARQ: symbols are buffered until the gap before them is filled. Both report progress to
//! the sender with `Feedback` packets.

use crate::{Config, Mode, ReceiverStats, RxInfo, TxKind};
use ut_core::coding::Decoder;
use ut_core::wire::{Ctrl, CtrlKind, Feedback, Header, PacketType};
use std::collections::{BTreeMap, VecDeque};

const FB_EVERY_PKTS: u32 = 16;
const FB_EVERY_US: u64 = 5_000;
const FB_IDLE_US: u64 = 50_000;

pub struct Receiver {
    cfg: Config,
    // fountain
    decoder: Decoder,
    // ARQ
    next_expected: u32,
    ooo: BTreeMap<u32, Vec<u8>>,
    arq_known_end: u32,
    delivered: VecDeque<(u32, Vec<u8>)>,
    // path accounting
    any_data: bool,
    highest_seq: u32,
    highest_at: u64,
    echo_tx_us: u32,
    recv_count: u32,
    lost_count: u32,
    arrivals: VecDeque<(u64, usize)>,
    // feedback scheduling
    pkts_since_fb: u32,
    last_fb_at: u64,
    loss_flag: bool,
    fb_seq: u32,
    finack_due: bool,
    total: Option<u32>,
    /// Per-path data packets received (multipath); empty when only path 0 is used.
    /// Per path: (packets received, tx_us of newest packet, arrival time of newest packet).
    path_counts: std::collections::BTreeMap<u8, (u32, u32, u64)>,
    /// Reordering guard: how late out-of-order packets have recently been (µs, decaying max).
    reorder_us: u64,
    /// Recent (time, dof_missing) samples; the reported deficit is their minimum over the guard.
    dof_hist: VecDeque<(u64, u32)>,
    stats: ReceiverStats,
}

impl Receiver {
    pub fn new(cfg: Config, now_us: u64) -> Self {
        let decoder = Decoder::new(cfg.symbol_size, cfg.max_window);
        Receiver {
            cfg,
            decoder,
            next_expected: 0,
            ooo: BTreeMap::new(),
            arq_known_end: 0,
            delivered: VecDeque::new(),
            any_data: false,
            highest_seq: 0,
            highest_at: now_us,
            echo_tx_us: 0,
            recv_count: 0,
            lost_count: 0,
            arrivals: VecDeque::new(),
            pkts_since_fb: 0,
            last_fb_at: now_us,
            loss_flag: false,
            fb_seq: 0,
            finack_due: false,
            total: None,
            path_counts: std::collections::BTreeMap::new(),
            reorder_us: 0,
            dof_hist: VecDeque::new(),
            stats: ReceiverStats::default(),
        }
    }

    fn decoded_upto(&self) -> u32 {
        match self.cfg.mode { Mode::Fountain => self.decoder.decoded_upto(), Mode::Arq => self.next_expected }
    }

    fn known_end(&self) -> u32 {
        match self.cfg.mode { Mode::Fountain => self.decoder.known_end(), Mode::Arq => self.arq_known_end }
    }

    /// The deficit to report: the smallest deficit seen over the reordering guard, so a gap
    /// that is just a packet still in flight on a slower path never triggers repairs. With no
    /// reordering observed the guard is zero and this is the live value.
    fn reported_dof(&mut self, now: u64) -> u32 {
        let live = self.dof_missing();
        self.reorder_us = self.reorder_us.saturating_sub(self.reorder_us / 64); // slow decay
        self.dof_hist.push_back((now, live));
        let guard = self.reorder_us;
        while let Some(&(t, _)) = self.dof_hist.front() {
            if now.saturating_sub(t) > guard && self.dof_hist.len() > 1 { self.dof_hist.pop_front(); } else { break; }
        }
        self.dof_hist.iter().map(|x| x.1).min().unwrap_or(live)
    }

    fn dof_missing(&self) -> u32 {
        match self.cfg.mode {
            Mode::Fountain => self.decoder.dof_missing(),
            Mode::Arq => self.arq_known_end.saturating_sub(self.next_expected).saturating_sub(self.ooo.len() as u32),
        }
    }

    fn account_path(&mut self, now: u64, h: &Header, len: usize) {
        if !self.any_data {
            self.any_data = true;
            self.lost_count = self.lost_count.wrapping_add(h.pkt_seq);
            self.highest_seq = h.pkt_seq;
            self.highest_at = now;
            self.echo_tx_us = h.tx_us;
        } else {
            let d = h.pkt_seq.wrapping_sub(self.highest_seq);
            if d != 0 && d < 0x8000_0000 {
                if d > 1 {
                    self.lost_count = self.lost_count.wrapping_add(d - 1);
                    self.stats.lost_inferred += (d - 1) as u64;
                    self.loss_flag = true;
                }
                self.highest_seq = h.pkt_seq;
                self.highest_at = now;
                self.echo_tx_us = h.tx_us;
            } else if d != 0 {
                // A late (reordered) packet we had counted as lost. Remember how late it was, so
                // gaps shorter than that are not reported as losses (multipath reordering).
                let late = now.saturating_sub(self.highest_at) + 2_000;
                self.reorder_us = self.reorder_us.max(late.min(200_000));
                self.lost_count = self.lost_count.wrapping_sub(1);
                self.stats.lost_inferred = self.stats.lost_inferred.saturating_sub(1);
            }
        }
        self.recv_count = self.recv_count.wrapping_add(1);
        if h.path_id != 0 || !self.path_counts.is_empty() {
            let e = self.path_counts.entry(h.path_id).or_insert((0, h.tx_us, now));
            e.0 = e.0.wrapping_add(1);
            if h.tx_us.wrapping_sub(e.1) < 0x8000_0000 { e.1 = h.tx_us; e.2 = now; }
        }
        self.stats.packets_recv += 1;
        self.pkts_since_fb += 1;
        self.arrivals.push_back((now, len));
        while let Some(&(t, _)) = self.arrivals.front() {
            if now.saturating_sub(t) > 100_000 { self.arrivals.pop_front(); } else { break; }
        }
    }

    fn delivery_bps(&self) -> u64 {
        if self.arrivals.len() < 2 { return 0; }
        let span = self.arrivals.back().unwrap().0 - self.arrivals.front().unwrap().0;
        if span < 2_000 { return 0; }
        let bytes: usize = self.arrivals.iter().skip(1).map(|a| a.1).sum();
        (bytes as u64 * 8 * 1_000_000) / span
    }

    fn drain_decoder(&mut self) {
        while let Some((i, s)) = self.decoder.pop_decoded() {
            self.stats.bytes_delivered += s.len() as u64;
            self.delivered.push_back((i, s));
        }
    }

    pub fn on_packet(&mut self, now_us: u64, pkt: &[u8]) -> Option<RxInfo> {
        let (h, body) = Header::parse(pkt).ok()?;
        if h.stream_id != self.cfg.stream_id { return None; }
        match h.ptype {
            PacketType::Source | PacketType::Repair => {
                if body.len() != self.cfg.symbol_size { return None; }
                self.account_path(now_us, &h, pkt.len());
                let is_repair = h.ptype == PacketType::Repair;
                let innovative = match self.cfg.mode {
                    Mode::Fountain => {
                        let r = if is_repair {
                            self.decoder.add_repair(h.sym_idx, h.win_len, h.seed, body)
                        } else {
                            self.decoder.add_source(h.sym_idx, body)
                        };
                        if !is_repair && h.sym_idx > self.decoder.decoded_upto() && self.decoder.dof_missing() > 0 {
                            self.loss_flag = true;
                        }
                        self.drain_decoder();
                        r
                    }
                    Mode::Arq => {
                        if is_repair { false } else { self.arq_accept(h.sym_idx, body) }
                    }
                };
                if innovative { self.stats.innovative += 1 } else { self.stats.redundant += 1 }
                let kind = if is_repair { TxKind::Repair } else if h.flags & ut_core::wire::flags::RETX != 0 { TxKind::Retransmit } else { TxKind::Source };
                Some(RxInfo { kind, innovative })
            }
            PacketType::Ctrl => {
                let c = Ctrl::parse(body).ok()?;
                if c.kind == CtrlKind::Fin {
                    self.total = Some(c.total_symbols);
                    self.finack_due = true;
                    if self.cfg.mode == Mode::Arq { self.arq_known_end = self.arq_known_end.max(c.total_symbols); }
                }
                Some(RxInfo { kind: TxKind::Ctrl, innovative: false })
            }
            _ => None,
        }
    }

    fn arq_accept(&mut self, idx: u32, body: &[u8]) -> bool {
        if idx < self.next_expected || self.ooo.contains_key(&idx) { return false; }
        if idx >= self.next_expected.saturating_add(self.cfg.max_window * 4) { return false; }
        self.arq_known_end = self.arq_known_end.max(idx + 1);
        if idx != self.next_expected { self.loss_flag = true; }
        self.ooo.insert(idx, body.to_vec());
        while let Some(s) = self.ooo.remove(&self.next_expected) {
            self.stats.bytes_delivered += s.len() as u64;
            self.delivered.push_back((self.next_expected, s));
            self.next_expected += 1;
        }
        true
    }

    fn fb_due(&self, now: u64) -> bool {
        let since = now.saturating_sub(self.last_fb_at);
        if !self.any_data { return false; }
        let min_gap = if self.cfg.mode == Mode::Arq { 1_000 } else { 2_000 };
        if self.loss_flag && since >= min_gap { return true; }
        if self.pkts_since_fb >= FB_EVERY_PKTS { return true; }
        if self.pkts_since_fb > 0 && since >= FB_EVERY_US { return true; }
        !self.is_finished_inner() && since >= FB_IDLE_US
    }

    pub fn poll_transmit(&mut self, now_us: u64, out: &mut Vec<u8>) -> bool {
        out.clear();
        if self.fb_due(now_us) || (self.finack_due && self.pkts_since_fb > 0) {
            let mut sack = Vec::new();
            if self.cfg.mode == Mode::Arq {
                let mut cur: Option<(u32, u32)> = None;
                for &k in self.ooo.keys() {
                    match cur {
                        Some((a, b)) if b == k => cur = Some((a, k + 1)),
                        Some(r) => { sack.push(r); if sack.len() == 32 { cur = None; break; } cur = Some((k, k + 1)); }
                        None => cur = Some((k, k + 1)),
                    }
                }
                if let Some(r) = cur { if sack.len() < 32 { sack.push(r); } }
            }
            let fb = Feedback {
                decoded_upto: self.decoded_upto(),
                dof_missing: self.reported_dof(now_us).min(u16::MAX as u32) as u16,
                known_end: self.known_end(),
                highest_seq: self.highest_seq,
                recv_count: self.recv_count,
                lost_count: self.lost_count,
                echo_tx_us: self.echo_tx_us,
                hold_us: now_us.saturating_sub(self.highest_at).min(u32::MAX as u64) as u32,
                delivery_bps: self.delivery_bps(),
                fb_seq: self.fb_seq,
                sack,
                paths: self.path_counts.iter().map(|(&p, &(c, echo, at))| (p, c, echo, now_us.saturating_sub(at).min(u32::MAX as u64) as u32)).collect(),
            };
            self.fb_seq = self.fb_seq.wrapping_add(1);
            Header { ptype: PacketType::Feedback, stream_id: self.cfg.stream_id, path_id: self.cfg.path_id, tx_us: now_us as u32, ..Default::default() }.write(out);
            fb.write(out);
            self.pkts_since_fb = 0;
            self.last_fb_at = now_us;
            self.loss_flag = false;
            self.stats.feedback_sent += 1;
            return true;
        }
        if self.finack_due {
            self.finack_due = false;
            Header { ptype: PacketType::Ctrl, stream_id: self.cfg.stream_id, path_id: self.cfg.path_id, tx_us: now_us as u32, ..Default::default() }.write(out);
            Ctrl { kind: CtrlKind::FinAck, symbol_size: self.cfg.symbol_size as u16, total_symbols: self.total.unwrap_or(0), mode: if self.cfg.mode == Mode::Arq { 1 } else { 0 } }.write(out);
            return true;
        }
        false
    }

    pub fn next_wakeup(&self) -> Option<u64> {
        if self.finack_due { return Some(self.last_fb_at); }
        if !self.any_data { return None; }
        let min_gap = if self.cfg.mode == Mode::Arq { 1_000 } else { 2_000 };
        if self.loss_flag { return Some(self.last_fb_at + min_gap); }
        if self.pkts_since_fb > 0 { return Some(self.last_fb_at + FB_EVERY_US); }
        if self.is_finished_inner() { None } else { Some(self.last_fb_at + FB_IDLE_US) }
    }

    pub fn pop_delivered(&mut self) -> Option<(u32, Vec<u8>)> {
        self.delivered.pop_front()
    }

    fn is_finished_inner(&self) -> bool {
        matches!(self.total, Some(t) if self.decoded_upto() >= t)
    }

    pub fn is_finished(&self) -> bool {
        self.is_finished_inner()
    }

    pub fn stats(&self) -> ReceiverStats {
        let mut s = self.stats;
        s.decoded_upto = self.decoded_upto();
        s.known_end = self.known_end();
        s.dof_missing = self.dof_missing();
        s.delivery_bps = self.delivery_bps();
        s
    }
}
