//! The sending side (fountain or ARQ), sans-I/O.
//!
//! Fountain: each source symbol is sent once; losses are covered by repair packets (random
//! combinations of the unacknowledged window), never by resending a specific symbol.
//! ARQ: selective repeat with SACK, the classic "resend the lost one" baseline.

use crate::cc::{Cc, CcSample};
use crate::{CcKind, Config, Mode, SenderStats, TxInfo, TxKind};
use ut_core::coding::Encoder;
use ut_core::wire::{flags, Ctrl, CtrlKind, Feedback, Header, PacketType, HEADER_LEN};
use std::collections::VecDeque;

/// Per-symbol bookkeeping for ARQ.
#[derive(Clone, Copy, Default)]
struct ArqSym {
    last_seq: u32,
    last_tx: u64,
    acked: bool,
    queued: bool,
}

#[derive(Clone, Copy)]
struct PendingRepair { flag: u8, why: u8 }

pub struct Sender {
    cfg: Config,
    enc: Encoder,
    cc: Cc,
    pkt_bytes: usize,
    // progress
    next_src: u32,
    acked_upto: u32,
    fb_dof_missing: u32,
    fb_known_end: u32,
    fb_highest_seq: u32,
    have_fb: bool,
    last_fb_seq: Option<u32>,
    last_fb_at: u64,
    // packet sequence & pacing
    pkt_seq: u32,
    tokens: f64,
    last_token_at: u64,
    // rtt
    srtt: u64,
    rttvar: u64,
    min_rtt: u64,
    // loss estimate (fountain proactive)
    loss_hist: VecDeque<(u64, i64, i64)>,
    last_recv_count: Option<u32>,
    last_lost_count: u32,
    loss_est: f64,
    loss_n: u32,
    // fountain repairs
    repair_queue: VecDeque<PendingRepair>,
    repairs_sent: VecDeque<u32>,
    seed_ctr: u32,
    src_since_repair: u32,
    /// Last time the receiver reported any loss (enables spare-capacity coding).
    loss_seen_at: Option<u64>,
    /// Multipath: the receiver reports several paths (judge in-flight data by time, not seq).
    multipath: bool,
    /// Recent RTT samples (2 s) for the slowest-path round trip.
    rtt_hist: VecDeque<(u64, u64)>,
    /// Send times of recent repairs.
    repair_times: VecDeque<u64>,
    /// Multipath: slowest path RTT as measured by the path scheduler.
    rtt_hint: u64,
    /// Source symbols sent since the last spare-capacity repair round.
    src_since_idle: u32,
    /// Spare-capacity repairs still to send in the current round.
    idle_left: u32,
    src_sent: VecDeque<(u32, u64)>, // (symbol, send time) for [acked_upto, next_src)
    last_timeout_at: u64,
    push_times: VecDeque<u64>, // push time of symbols [enc.base(), enc.end())
    deadline_fired_for: Option<u32>,
    // ARQ
    arq: VecDeque<ArqSym>, // symbols [acked_upto, next_src)
    retx: VecDeque<u32>,
    max_acked_seq: u32,
    last_ack_progress: u64,
    // finish
    finished: bool,
    total: u32,
    fin_acked: bool,
    next_fin_at: u64,
    stats: SenderStats,
}

impl Sender {
    pub fn new(cfg: Config, now_us: u64) -> Self {
        let pkt_bytes = cfg.symbol_size + HEADER_LEN + 28;
        let cc = Cc::new(cfg.cc, cfg.initial_rate_bps, cfg.max_rate_bps, pkt_bytes);
        Sender {
            enc: Encoder::new(cfg.symbol_size),
            cc,
            pkt_bytes,
            next_src: 0,
            acked_upto: 0,
            fb_dof_missing: 0,
            fb_known_end: 0,
            fb_highest_seq: 0,
            have_fb: false,
            last_fb_seq: None,
            last_fb_at: now_us,
            pkt_seq: 0,
            tokens: 2.0,
            last_token_at: now_us,
            srtt: 0,
            rttvar: 0,
            min_rtt: 0,
            loss_hist: VecDeque::new(),
            last_recv_count: None,
            last_lost_count: 0,
            loss_est: 0.0,
            loss_n: 0,
            repair_queue: VecDeque::new(),
            repairs_sent: VecDeque::new(),
            seed_ctr: 1,
            src_since_repair: 0,
            loss_seen_at: None,
            multipath: false,
            rtt_hist: VecDeque::new(),
            repair_times: VecDeque::new(),
            rtt_hint: 0,
            src_since_idle: 0,
            idle_left: 0,
            src_sent: VecDeque::new(),
            last_timeout_at: 0,
            push_times: VecDeque::new(),
            deadline_fired_for: None,
            arq: VecDeque::new(),
            retx: VecDeque::new(),
            max_acked_seq: 0,
            last_ack_progress: now_us,
            finished: false,
            total: 0,
            fin_acked: false,
            next_fin_at: 0,
            stats: SenderStats::default(),
            cfg,
        }
    }

    fn srtt_or(&self, d: u64) -> u64 { if self.srtt == 0 { d } else { self.srtt } }

    fn rto(&self) -> u64 {
        if self.srtt == 0 { return 200_000; }
        (self.srtt + 4 * self.rttvar).max(20_000).max(self.srtt * 5 / 4)
    }

    pub fn can_push(&self) -> bool {
        !self.finished && self.enc.end() - self.enc.base() < self.cfg.max_window
    }

    pub fn push(&mut self, now_us: u64, symbol: &[u8]) -> u32 {
        let idx = self.enc.push(&symbol[..symbol.len().min(self.cfg.symbol_size)]);
        self.push_times.push_back(now_us);
        self.stats.pushed = self.enc.end();
        idx
    }

    pub fn finish(&mut self, now_us: u64) {
        if !self.finished {
            self.finished = true;
            self.total = self.enc.end();
            self.next_fin_at = now_us;
        }
    }

    // ------------------------------------------------------------------ feedback

    pub fn on_packet(&mut self, now_us: u64, pkt: &[u8]) {
        let Ok((h, body)) = Header::parse(pkt) else { return };
        if h.stream_id != self.cfg.stream_id { return; }
        match h.ptype {
            PacketType::Feedback => {
                if let Ok(fb) = Feedback::parse(body) { self.on_feedback(now_us, &fb); }
            }
            PacketType::Ctrl => {
                if let Ok(c) = Ctrl::parse(body) {
                    if c.kind == CtrlKind::FinAck && self.finished && c.total_symbols == self.total {
                        self.fin_acked = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn on_feedback(&mut self, now: u64, fb: &Feedback) {
        // Ignore stale (reordered) feedback.
        if let Some(prev) = self.last_fb_seq {
            let d = fb.fb_seq.wrapping_sub(prev);
            if d == 0 || d >= 0x8000_0000 { return; }
        }
        self.last_fb_seq = Some(fb.fb_seq);
        self.have_fb = true;
        self.last_fb_at = now;

        // RTT sample.
        let rtt = (now as u32).wrapping_sub(fb.echo_tx_us).saturating_sub(fb.hold_us) as u64;
        let rtt = if rtt > 0 && rtt < 30_000_000 { rtt } else { 0 };
        if rtt > 0 {
            if self.srtt == 0 { self.srtt = rtt; self.rttvar = rtt / 2; } else {
                let err = self.srtt.abs_diff(rtt);
                self.rttvar = (3 * self.rttvar + err) / 4;
                self.srtt = (7 * self.srtt + rtt) / 8;
            }
            self.min_rtt = if self.min_rtt == 0 { rtt } else { self.min_rtt.min(rtt) };
            self.rtt_hist.push_back((now, rtt));
        }

        // Loss estimate from cumulative counters (last ~2 s). The receiver's lost counter can go
        // DOWN when a reordered packet turns up late, so deltas are signed: a late arrival cancels
        // the loss it was first counted as. (Counting only increases would make a reordering
        // multipath link look lossy.)
        if let Some(prev) = self.last_recv_count {
            let dr = fb.recv_count.wrapping_sub(prev) as i32 as i64;
            let dl = fb.lost_count.wrapping_sub(self.last_lost_count) as i32 as i64;
            if (0..1_000_000).contains(&dr) && dl.abs() < 1_000_000 { self.loss_hist.push_back((now, dr, dl)); }
        }
        self.last_recv_count = Some(fb.recv_count);
        self.last_lost_count = fb.lost_count;
        while let Some(&(t, _, _)) = self.loss_hist.front() {
            if now.saturating_sub(t) > 2_000_000 { self.loss_hist.pop_front(); } else { break; }
        }
        let (r, l) = self.loss_hist.iter().fold((0i64, 0i64), |a, x| (a.0 + x.1, a.1 + x.2));
        let l = l.max(0);
        self.loss_n = (r + l).max(0) as u32;
        self.loss_est = if r + l > 0 { l as f64 / (r + l) as f64 } else { 0.0 };
        if l > 0 { self.loss_seen_at = Some(now); }

        if fb.highest_seq.wrapping_sub(self.fb_highest_seq) < 0x8000_0000 { self.fb_highest_seq = fb.highest_seq; }
        self.fb_known_end = fb.known_end;
        self.fb_dof_missing = fb.dof_missing as u32;
        self.multipath = fb.paths.len() > 1;
        while let Some(&(t, _)) = self.rtt_hist.front() { if now.saturating_sub(t) > 2_000_000 && self.rtt_hist.len() > 1 { self.rtt_hist.pop_front(); } else { break; } }

        let mut newly_acked = 0u64;
        if fb.decoded_upto > self.acked_upto && fb.decoded_upto <= self.enc.end() {
            newly_acked += (fb.decoded_upto - self.acked_upto) as u64;
            if self.cfg.mode == Mode::Arq {
                for _ in self.acked_upto..fb.decoded_upto {
                    if let Some(s) = self.arq.pop_front() { if s.acked { newly_acked -= 1; } }
                }
            }
            let drop_n = (fb.decoded_upto - self.enc.base()) as usize;
            for _ in 0..drop_n.min(self.push_times.len()) { self.push_times.pop_front(); }
            self.acked_upto = fb.decoded_upto;
            while let Some(&(i, _)) = self.src_sent.front() { if i < self.acked_upto { self.src_sent.pop_front(); } else { break; } }
            self.enc.release_upto(fb.decoded_upto);
            self.last_ack_progress = now;
        }

        match self.cfg.mode {
            Mode::Arq => newly_acked += self.arq_on_feedback(now, fb),
            Mode::Fountain => self.fountain_on_feedback(now),
        }

        self.cc.on_feedback(now, CcSample { delivery_bps: fb.delivery_bps, rtt_us: rtt, srtt_us: self.srtt, newly_acked });
    }

    /// Slowest recent round trip (multipath: the slow path's RTT).
    fn rtt_max(&self) -> u64 {
        // Multipath: the scheduler's smoothed per-path RTTs (live paths only) react within a few
        // round trips; a 2 s worst-sample window would stay inflated after a failover burst.
        if self.multipath && self.rtt_hint > 0 { return self.rtt_hint; }
        self.rtt_hist.iter().map(|x| x.1).max().unwrap_or(self.srtt_or(100_000))
    }

    /// Multipath: tell the sender the slowest live path's RTT (the newest-packet echo only ever
    /// measures the fastest path).
    pub fn set_rtt_hint(&mut self, rtt_us: u64) { self.rtt_hint = rtt_us; }

    /// Multipath: queue `n` fresh repairs now, e.g. one per packet stranded on a path that just
    /// died, so the receiver does not wait for a timeout to fill those holes. Fountain only.
    pub fn queue_repairs(&mut self, n: u32) {
        if self.cfg.mode != Mode::Fountain { return; }
        for _ in 0..n.min(1024) { self.repair_queue.push_back(PendingRepair { flag: flags::TAIL, why: 2 }); }
    }

    /// Multipath: packets that may still arrive and reduce the receiver's deficit, judged by
    /// time (sent within the slowest round trip), because sequence numbers from a fast path
    /// overtake packets still travelling on a slow one.
    fn in_flight_useful(&self, now: u64) -> u32 {
        let since = now.saturating_sub(self.rtt_max() + self.rtt_max() / 8 + 5_000);
        let reps = self.repair_times.iter().rev().take_while(|&&t| t > since).count();
        let srcs = self.src_sent.iter().rev().take_while(|x| x.1 > since).filter(|x| x.0 < self.fb_known_end).count();
        (reps + srcs) as u32
    }

    fn fountain_on_feedback(&mut self, now: u64) {
        // Repairs still in flight: sent after the newest packet the receiver has seen.
        let hs = self.fb_highest_seq;
        while let Some(&s) = self.repairs_sent.front() {
            if s.wrapping_sub(hs) >= 0x8000_0000 || s == hs { self.repairs_sent.pop_front(); } else { break; }
        }
        let d = self.fb_dof_missing;
        if d > 0 {
            let in_flight = if self.multipath { self.in_flight_useful(now) + self.repair_queue.len() as u32 } else { (self.repairs_sent.len() + self.repair_queue.len()) as u32 };
            // Cover the repairs that will themselves be lost, plus a small safety term.
            let p = self.loss_est.clamp(0.0, 0.5);
            let df = d as f64;
            let margin = (df * p / (1.0 - p) + 2.0 * (df * p).sqrt()).ceil().max(1.0) as u32;
            let want = d.saturating_sub(in_flight);
            if want > 0 {
                for _ in 0..(want + margin).min(256) { self.repair_queue.push_back(PendingRepair { flag: 0, why: 0 }); }
            }
        }
    }

    /// Returns symbols newly SACKed.
    fn arq_on_feedback(&mut self, now: u64, fb: &Feedback) -> u64 {
        let base = self.acked_upto;
        let mut newly = 0u64;
        for &(a, b) in &fb.sack {
            if b <= a || a < base { continue; }
            for i in a..b.min(self.next_src) {
                if let Some(s) = self.arq.get_mut((i - base) as usize) {
                    if !s.acked {
                        s.acked = true;
                        newly += 1;
                        if s.last_seq.wrapping_sub(self.max_acked_seq) < 0x8000_0000 { self.max_acked_seq = s.last_seq; }
                    }
                }
            }
        }
        if newly > 0 { self.last_ack_progress = now; }
        // The newest packet the receiver has seen is the reordering frontier: anything sent
        // 3+ packets before it and still unacknowledged is presumed lost.
        if self.have_fb && fb.highest_seq.wrapping_sub(self.max_acked_seq) < 0x8000_0000 {
            self.max_acked_seq = fb.highest_seq;
        }
        let mut lost = false;
        let frontier = self.max_acked_seq;
        for (k, s) in self.arq.iter_mut().enumerate() {
            if s.acked || s.queued || s.last_tx == 0 { continue; }
            if frontier.wrapping_sub(s.last_seq) >= 3 && frontier.wrapping_sub(s.last_seq) < 0x8000_0000 {
                s.queued = true;
                self.retx.push_back(base + k as u32);
                lost = true;
            }
        }
        if lost { self.cc.on_loss(now); }
        newly
    }

    fn arq_check_rto(&mut self, now: u64) {
        let rto = self.rto();
        let base = self.acked_upto;
        let mut fired = false;
        for (k, s) in self.arq.iter_mut().enumerate() {
            if s.acked || s.queued || s.last_tx == 0 { continue; }
            if now.saturating_sub(s.last_tx) > rto {
                s.queued = true;
                self.retx.push_back(base + k as u32);
                fired = true;
            }
        }
        if fired {
            // Like TCP on a retransmission timeout: everything in flight is presumed gone, so the
            // in-flight count resets. Without this, a fully lost window never shrinks the count
            // and the resend can never be sent (a deadlock).
            self.fb_highest_seq = self.pkt_seq.wrapping_sub(1);
            self.have_fb = true;
            if now.saturating_sub(self.last_ack_progress) > (2 * self.srtt_or(100_000)).max(200_000) {
                self.cc.on_timeout(now);
                self.last_ack_progress = now;
            } else {
                self.cc.on_loss(now);
            }
        }
    }

    // ------------------------------------------------------------------ transmit

    fn inflight(&self) -> u64 {
        self.pkt_seq.wrapping_sub(self.fb_highest_seq).wrapping_sub(if self.have_fb { 1 } else { 0 }) as u64
    }

    fn refill(&mut self, now: u64) {
        let rate = self.cc.pacing_bps(now);
        let pkt_bits = (self.pkt_bytes * 8) as f64;
        let depth = (rate * 0.002 / pkt_bits).max(2.0);
        let dt = now.saturating_sub(self.last_token_at) as f64 / 1e6;
        self.tokens = (self.tokens + dt * rate / pkt_bits).min(depth);
        self.last_token_at = now;
    }

    fn proactive_rate(&self) -> f64 {
        if self.loss_est <= 0.0 || self.loss_n == 0 { return 0.0; }
        let p = self.loss_est;
        let n = self.loss_n.max(1) as f64;
        (p + 2.0 * (p * (1.0 - p) / n).sqrt()).clamp(0.0, 0.4)
    }

    fn repair_window(&self) -> Option<(u32, u16)> {
        let start = self.acked_upto.max(self.enc.base());
        let end = self.next_src;
        if end <= start { return None; }
        let len = (end - start).min(self.cfg.max_window).min(u16::MAX as u32);
        Some((start, len as u16))
    }

    /// Spare-capacity coding: when the application has nothing new to send (a live stream uses
    /// a sliver of the link) and loss was seen in the last 10 s, fill some idle pacing slots
    /// with repairs over the unconfirmed window. A lost frame is then rebuilt from the very next
    /// packet, with no round trip. Costs nothing on a clean link (off) and nothing for bulk
    /// transfers (never idle); always paced, so it never adds congestion beyond the pacing rate.
    fn spare_repair_ok(&self, now: u64) -> bool {
        let Some(t) = self.loss_seen_at else { return false };
        if now.saturating_sub(t) > 10_000_000 || self.next_src < self.enc.end() { return false; }
        if self.repair_window().is_none() || self.inflight() >= self.cc.inflight_cap() { return false; }
        // Finish a started round; otherwise start one every `spacing` source symbols.
        self.idle_left > 0 || self.src_since_idle >= self.spare_spacing(now)
    }

    /// Repairs per round, by measured loss.
    fn spare_round_size(&self) -> u32 {
        let p = self.loss_est;
        if p < 0.02 { 1 } else if p < 0.08 { 2 } else { 3 }
    }

    /// Source rate over the last second (bits/s), from the send log.
    fn source_rate_bps(&self, now: u64) -> f64 {
        let n = self.src_sent.iter().rev().take_while(|x| now.saturating_sub(x.1) <= 1_000_000).count();
        n as f64 * (self.pkt_bytes * 8) as f64
    }

    /// Redundancy is priced by the link's spare capacity, not by the stream's size: if the
    /// stream plus a repair round after every symbol stays under a quarter of the measured link
    /// rate, repair after every symbol (instant recovery). Otherwise space rounds out so the
    /// repairs use at most that quarter.
    fn spare_spacing(&self, now: u64) -> u32 {
        let k = self.spare_round_size() as f64;
        let src = self.source_rate_bps(now).max(1.0);
        let budget = 0.25 * self.cc.btlbw_bps() - src;
        if budget <= 0.0 { return u32::MAX; }
        ((src * k / budget).ceil() as u32).max(1)
    }

    /// How long a sent symbol may stay unconfirmed before we presume it lost.
    fn timeout_after(&self) -> u64 {
        let srtt = if self.multipath { self.rtt_max() } else { self.srtt_or(100_000) };
        srtt + (srtt / 4).max(10_000) + self.rttvar
    }

    /// Sender-side loss detection for fountain (the counterpart of an ARQ timeout): symbols sent
    /// long enough ago that the receiver should have reported them, but which it has never even
    /// seen, are covered with fresh repairs. This catches whole lost bursts and lost tails,
    /// which the receiver cannot notice until a later packet arrives.
    fn timeout_repairs(&mut self, now: u64) {
        let wait = self.timeout_after();
        if now < self.last_timeout_at + wait / 2 { return; }
        let cutoff = now.saturating_sub(wait);
        let old_end = match self.src_sent.iter().take_while(|x| x.1 <= cutoff).last() { Some(&(i, _)) => i + 1, None => return };
        let seen_end = self.fb_known_end.max(self.acked_upto);
        if old_end <= seen_end && self.fb_dof_missing == 0 { return; }
        let d = self.fb_dof_missing + old_end.saturating_sub(seen_end);
        // Judged by time, never by sequence numbers: if the last repairs are themselves lost,
        // nothing newer arrives to prove it, and they would count as in flight forever (the
        // transfer then hangs just before its end). Only repairs count here: the deficit is
        // about symbols old enough to be presumed lost.
        let in_flight = (self.repair_times.iter().rev().take_while(|&&t| t > cutoff).count() + self.repair_queue.len()) as u32;
        let want = d.saturating_sub(in_flight);
        if want == 0 { return; }
        self.last_timeout_at = now;
        for _ in 0..(want + 1).min(256) { self.repair_queue.push_back(PendingRepair { flag: flags::TAIL, why: 2 }); }
    }

    fn deadline_check(&mut self, now: u64) {
        let Some(deadline) = self.cfg.deadline_us else { return };
        if self.cfg.mode != Mode::Fountain || self.fb_dof_missing == 0 { return; }
        let oldest = self.acked_upto;
        if oldest >= self.next_src || self.deadline_fired_for == Some(oldest) { return; }
        let Some(&pt) = self.push_times.get((oldest - self.enc.base()) as usize) else { return };
        let owd = self.srtt_or(50_000) / 2;
        if now.saturating_sub(pt) + owd + 5_000 >= deadline {
            self.deadline_fired_for = Some(oldest);
            self.repair_queue.push_front(PendingRepair { flag: flags::DEADLINE, why: 4 });
        }
    }

    /// What would be sent next, ignoring pacing. (kind, is_ready)
    fn next_kind(&self, now: u64) -> Option<TxKind> {
        if self.finished && !self.fin_acked && now >= self.next_fin_at { return Some(TxKind::Ctrl); }
        let cap = self.cc.inflight_cap();
        match self.cfg.mode {
            Mode::Fountain => {
                if !self.repair_queue.is_empty() && self.repair_window().is_some() { return Some(TxKind::Repair); }
                if self.next_src < self.enc.end() && self.inflight() < cap { return Some(TxKind::Source); }
                if self.spare_repair_ok(now) { return Some(TxKind::Repair); }
                None
            }
            Mode::Arq => {
                if !self.retx.is_empty() && (self.inflight() < cap || self.cfg.cc != CcKind::LossBased) { return Some(TxKind::Retransmit); }
                if self.next_src < self.enc.end() && self.inflight() < cap { return Some(TxKind::Source); }
                None
            }
        }
    }

    pub fn poll_transmit(&mut self, now_us: u64, out: &mut Vec<u8>) -> Option<TxInfo> {
        out.clear();
        let now = now_us;
        if self.cfg.mode == Mode::Arq { self.arq_check_rto(now); }
        self.deadline_check(now);
        if self.cfg.mode == Mode::Fountain { self.timeout_repairs(now); }
        self.refill(now);
        let kind = self.next_kind(now)?;
        if kind != TxKind::Ctrl && self.tokens < 1.0 { return None; }

        let mut h = Header { stream_id: self.cfg.stream_id, path_id: self.cfg.path_id, tx_us: now as u32, ..Default::default() };
        let info = match kind {
            TxKind::Ctrl => {
                h.ptype = PacketType::Ctrl;
                h.write(out);
                Ctrl { kind: CtrlKind::Fin, symbol_size: self.cfg.symbol_size as u16, total_symbols: self.total, mode: if self.cfg.mode == Mode::Arq { 1 } else { 0 } }.write(out);
                self.next_fin_at = now + self.srtt_or(50_000).max(20_000);
                TxInfo { kind, sym_idx: self.total, win_len: 0, len: out.len(), pkt_seq: 0 }
            }
            TxKind::Source => {
                let idx = self.next_src;
                h.ptype = PacketType::Source;
                h.sym_idx = idx;
                h.pkt_seq = self.pkt_seq;
                if self.finished && idx + 1 == self.total { h.flags |= flags::LAST; }
                h.write(out);
                out.extend_from_slice(self.enc.source(idx).expect("held"));
                self.next_src += 1;
                self.stats.source_sent += 1;
                if self.cfg.mode == Mode::Arq {
                    self.arq.push_back(ArqSym { last_seq: self.pkt_seq, last_tx: now.max(1), ..Default::default() });
                } else {
                    self.src_sent.push_back((idx, now));
                    self.src_since_idle += 1;
                    self.src_since_repair += 1;
                    let r = self.proactive_rate();
                    if r > 0.0 && self.src_since_repair as f64 >= (1.0 / r).floor() {
                        self.src_since_repair = 0;
                        self.repair_queue.push_back(PendingRepair { flag: 0, why: 1 });
                    }
                }
                self.finish_packet(TxInfo { kind, sym_idx: idx, win_len: 0, len: 0, pkt_seq: h.pkt_seq }, out)
            }
            TxKind::Retransmit => {
                let idx = self.retx.pop_front().unwrap();
                if idx < self.acked_upto { return None; }
                let k = (idx - self.acked_upto) as usize;
                let acked = self.arq.get(k).map(|s| s.acked).unwrap_or(true);
                if acked { return None; }
                h.ptype = PacketType::Source;
                h.flags |= flags::RETX;
                h.sym_idx = idx;
                h.pkt_seq = self.pkt_seq;
                h.write(out);
                out.extend_from_slice(self.enc.source(idx).expect("held"));
                if let Some(s) = self.arq.get_mut(k) { s.last_seq = self.pkt_seq; s.last_tx = now.max(1); s.queued = false; }
                self.stats.retx_sent += 1;
                self.finish_packet(TxInfo { kind, sym_idx: idx, win_len: 0, len: 0, pkt_seq: h.pkt_seq }, out)
            }
            TxKind::Repair => {
                let (start, len) = self.repair_window()?;
                let flag = match self.repair_queue.pop_front() {
                    Some(p) => { self.stats.repair_why[p.why as usize] += 1; p.flag }
                    None => {
                        self.stats.repair_why[3] += 1;
                        if self.idle_left == 0 { self.idle_left = self.spare_round_size(); self.src_since_idle = 0; }
                        self.idle_left -= 1;
                        0
                    }
                };
                let seed = self.seed_ctr;
                self.seed_ctr = self.seed_ctr.wrapping_add(1).max(1);
                h.ptype = PacketType::Repair;
                h.flags |= flag;
                h.sym_idx = start;
                h.win_len = len;
                h.seed = seed;
                h.pkt_seq = self.pkt_seq;
                h.write(out);
                let mut payload = Vec::new();
                if !self.enc.repair(start, len, seed, &mut payload) { out.clear(); return None; }
                out.extend_from_slice(&payload);
                self.repairs_sent.push_back(self.pkt_seq);
                self.repair_times.push_back(now);
                while let Some(&t) = self.repair_times.front() { if now.saturating_sub(t) > 3_000_000 { self.repair_times.pop_front(); } else { break; } }
                self.stats.repair_sent += 1;
                self.finish_packet(TxInfo { kind, sym_idx: start, win_len: len, len: 0, pkt_seq: h.pkt_seq }, out)
            }
            TxKind::Feedback => unreachable!(),
        };
        self.stats.packets_sent += 1;
        self.stats.bytes_sent += out.len() as u64;
        Some(info)
    }

    fn finish_packet(&mut self, mut info: TxInfo, out: &[u8]) -> TxInfo {
        self.pkt_seq = self.pkt_seq.wrapping_add(1);
        self.tokens -= 1.0;
        info.len = out.len();
        info
    }

    pub fn next_wakeup(&self) -> Option<u64> {
        let now = self.last_token_at;
        let mut t: Option<u64> = None;
        let mut take = |x: u64| t = Some(t.map_or(x, |y: u64| y.min(x)));
        if self.finished && !self.fin_acked { take(self.next_fin_at); }
        if self.cfg.mode == Mode::Fountain {
            if let Some(&(_, t0)) = self.src_sent.front() { take((t0 + self.timeout_after()).max(self.last_timeout_at + self.timeout_after() / 2)); }
        }
        if self.cfg.mode == Mode::Arq {
            let rto = self.rto();
            if let Some(s) = self.arq.iter().find(|s| !s.acked && !s.queued && s.last_tx != 0) { take(s.last_tx + rto + 1); }
        }
        if self.cfg.mode == Mode::Fountain && self.cfg.deadline_us.is_some() && self.fb_dof_missing > 0 {
            take(now + 5_000);
        }
        // Pacing: when is the next token, if something is waiting for one.
        let cap = self.cc.inflight_cap();
        let waiting = !self.repair_queue.is_empty()
            || (self.cfg.mode == Mode::Fountain && self.spare_repair_ok(now))
            || !self.retx.is_empty()
            || (self.next_src < self.enc.end() && self.inflight() < cap);
        if waiting {
            let rate = self.cc.pacing_bps(now);
            let pkt_bits = (self.pkt_bytes * 8) as f64;
            let need = (1.0 - self.tokens).max(0.0);
            take(now + (need * pkt_bits / rate * 1e6).ceil() as u64);
        }
        t
    }

    /// Multipath: a path died or came back. Re-learn the link model, since the old minimum RTT
    /// and bandwidth no longer describe the paths in use.
    /// `rate_bps` is the measured delivery rate of the paths still alive (0 = unknown).
    pub fn on_path_change(&mut self, now_us: u64, rate_bps: u64) {
        self.cc.reset_model(now_us, rate_bps);
        self.min_rtt = 0;
    }

    pub fn is_done(&self) -> bool {
        self.finished && self.fin_acked && self.acked_upto >= self.total
    }

    pub fn stats(&self) -> SenderStats {
        let mut s = self.stats;
        s.pacing_bps = self.cc.pacing_bps(self.last_token_at) as u64;
        s.srtt_us = self.srtt;
        s.min_rtt_us = self.min_rtt;
        s.loss_est = self.loss_est;
        s.cwnd_pkts = self.cc.cwnd_pkts();
        s.inflight_pkts = self.inflight();
        s.acked_upto = self.acked_upto;
        s.pushed = self.enc.end();
        s.dof_missing = self.fb_dof_missing;
        s
    }
}
