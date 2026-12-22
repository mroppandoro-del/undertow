//! Multipath: spread one coded stream over several links at once.
//!
//! With numbered packets, multipath is painful: paths have different delays, so packets arrive
//! out of order, and a resend scheme mistakes that for loss. With equations it is natural: any
//! packet from any path is useful, so the receiver just counts arrivals. A path that dies mid-
//! transfer only removes capacity; the equations still in flight elsewhere fill the hole.
//!
//! [`PathScheduler`] decides which path each packet takes. It learns every path's delivery rate
//! from the receiver's per-path counters (`Feedback::paths`), weights paths by it (smooth weighted
//! round robin), declares a path dead when it stops delivering, and keeps probing dead paths
//! lightly so they come back when they recover.
//!
//! [`run_multipath`] is a deterministic simulation of a sender and receiver joined by N links.

use crate::payload;
use crate::{Config, Receiver, Sender};
use ut_core::wire::{Feedback, Header, PacketType};
use ut_impair::{Fate, LinkConfig, LinkModel};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

const DEAD_AFTER_US: u64 = 300_000;
const PROBE_EVERY: u32 = 50;

#[derive(Clone, Debug)]
struct PathState {
    sent: u32,
    recv: u32,
    sent_at_progress: u32,
    last_progress_at: u64,
    last_sample_at: u64,
    last_sample_recv: u32,
    rate_pps: f64,
    credit: f64,
    alive: bool,
    srtt_us: u64,
}

/// Chooses a path for every outgoing packet.
pub struct PathScheduler {
    paths: Vec<PathState>,
    picks: u32,
    changed: bool,
    /// Packets stranded on paths that just died (sent after their last delivery).
    stranded: u32,
}

impl PathScheduler {
    pub fn new(n: usize, now: u64) -> Self {
        let p = PathState { sent: 0, recv: 0, sent_at_progress: 0, last_progress_at: now, last_sample_at: now, last_sample_recv: 0, rate_pps: 1000.0, credit: 0.0, alive: true, srtt_us: 0 };
        PathScheduler { paths: vec![p; n.max(1)], picks: 0, changed: false, stranded: 0 }
    }

    pub fn len(&self) -> usize { self.paths.len() }

    /// Grow to `n` paths (new paths start alive with a default rate estimate).
    pub fn ensure_paths(&mut self, n: usize) {
        while self.paths.len() < n {
            let mut p = self.paths[0].clone();
            p.sent = 0; p.recv = 0; p.sent_at_progress = 0; p.last_sample_recv = 0; p.rate_pps = 1000.0; p.credit = 0.0; p.alive = true; p.srtt_us = 0;
            self.paths.push(p);
        }
    }
    pub fn is_empty(&self) -> bool { self.paths.is_empty() }

    /// Feed the receiver's per-path cumulative counters.
    pub fn on_feedback(&mut self, now: u64, counts: &[(u8, u32, u32, u32)]) {
        for &(id, c, echo, hold) in counts {
            let Some(p) = self.paths.get_mut(id as usize) else { continue };
            // Per-path RTT from the echo of the newest packet received on this path.
            let rtt = (now as u32).wrapping_sub(echo).saturating_sub(hold) as u64;
            if rtt > 0 && rtt < 10_000_000 { p.srtt_us = if p.srtt_us == 0 { rtt } else { (7 * p.srtt_us + rtt) / 8 }; }
            if c.wrapping_sub(p.recv) < 0x8000_0000 && c != p.recv {
                p.recv = c;
                p.last_progress_at = now;
                p.sent_at_progress = p.sent;
                if !p.alive { p.alive = true; p.credit = 0.0; self.changed = true; }
            }
            let dt = now.saturating_sub(p.last_sample_at);
            if dt >= 100_000 {
                let got = p.recv.wrapping_sub(p.last_sample_recv) as f64;
                let sample = got * 1e6 / dt as f64;
                p.rate_pps = if p.rate_pps <= 0.0 { sample } else { 0.7 * p.rate_pps + 0.3 * sample };
                p.last_sample_at = now;
                p.last_sample_recv = p.recv;
            }
        }
    }

    fn update_liveness(&mut self, now: u64) {
        for i in 0..self.paths.len() {
            // Never declare the last live path dead: there is nothing to fail over to.
            let others_alive = self.paths.iter().enumerate().any(|(j, q)| j != i && q.alive);
            let p = &mut self.paths[i];
            let outstanding = p.sent.wrapping_sub(p.sent_at_progress);
            // Silent for 4 of its own round trips (at least 150 ms, at most DEAD_AFTER_US).
            let quiet = if p.srtt_us > 0 { (4 * p.srtt_us).clamp(150_000, DEAD_AFTER_US) } else { DEAD_AFTER_US };
            if p.alive && others_alive && outstanding > 20 && now.saturating_sub(p.last_progress_at) > quiet {
                p.alive = false;
                self.changed = true;
                self.stranded += outstanding;
            }
        }
    }

    /// Sum of live paths' measured delivery rates (bits/s for `pkt_bytes`-sized packets).
    pub fn alive_rate_bps(&self, pkt_bytes: usize) -> f64 {
        self.paths.iter().filter(|p| p.alive).map(|p| p.rate_pps).sum::<f64>() * (pkt_bytes * 8) as f64
    }

    /// True once after any path died or came back.
    pub fn take_changed(&mut self) -> bool { std::mem::take(&mut self.changed) }

    /// Packets stranded on paths that died since the last call; each needs one fresh equation.
    pub fn take_stranded(&mut self) -> u32 { std::mem::take(&mut self.stranded) }

    /// Pick the path for the next packet.
    pub fn pick(&mut self, now: u64) -> u8 {
        self.update_liveness(now);
        self.picks = self.picks.wrapping_add(1);
        // Light probing keeps dead paths measurable so they can come back.
        if self.picks % PROBE_EVERY == 0 {
            if let Some(i) = self.paths.iter().position(|p| !p.alive) {
                self.paths[i].sent = self.paths[i].sent.wrapping_add(1);
                return i as u8;
            }
        }
        let alive: Vec<usize> = (0..self.paths.len()).filter(|&i| self.paths[i].alive).collect();
        let pool = if alive.is_empty() { (0..self.paths.len()).collect() } else { alive };
        let total: f64 = pool.iter().map(|&i| self.paths[i].rate_pps.max(50.0)).sum();
        let mut best = pool[0];
        for &i in &pool {
            self.paths[i].credit += self.paths[i].rate_pps.max(50.0);
            if self.paths[i].credit > self.paths[best].credit { best = i; }
        }
        self.paths[best].credit -= total;
        self.paths[best].sent = self.paths[best].sent.wrapping_add(1);
        best as u8
    }

    /// Largest smoothed RTT among live paths (µs), 0 if unknown.
    pub fn max_rtt_us(&self) -> u64 {
        self.paths.iter().filter(|p| p.alive).map(|p| p.srtt_us).max().unwrap_or(0)
    }

    /// (alive, estimated packets/s) per path.
    pub fn status(&self) -> Vec<(bool, f64)> {
        self.paths.iter().map(|p| (p.alive, p.rate_pps)).collect()
    }
}

/// Rewrite the path id of an encoded packet (header byte 4).
pub fn stamp_path(pkt: &mut [u8], path: u8) {
    if pkt.len() > 4 { pkt[4] = path; }
}

/// One link of a multipath simulation, with an optional moment it fails completely.
#[derive(Clone, Debug)]
pub struct PathSpec { pub fwd: LinkConfig, pub rev: LinkConfig, pub cut_at_us: Option<u64> }

#[derive(Clone, Debug, Default)]
pub struct MultiResult {
    pub completed: bool,
    pub verified: bool,
    pub completion_us: u64,
    pub goodput_bps: f64,
    pub overhead: f64,
    /// Longest gap between in-order deliveries (µs).
    pub max_gap_us: u64,
    /// Data packets sent on each path.
    pub per_path_sent: Vec<u64>,
    /// Packets dropped by each path's queue (congestion) and by random loss.
    pub per_path_drops: Vec<(u64, u64)>,
    pub sender: crate::SenderStats,
}

struct Ev { at: u64, seq: u64, to_rx: bool, bytes: Vec<u8> }
impl PartialEq for Ev { fn eq(&self, o: &Self) -> bool { (self.at, self.seq) == (o.at, o.seq) } }
impl Eq for Ev {}
impl PartialOrd for Ev { fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(o)) } }
impl Ord for Ev { fn cmp(&self, o: &Self) -> std::cmp::Ordering { (self.at, self.seq).cmp(&(o.at, o.seq)) } }

/// Live view of a multipath simulation.
#[derive(Clone, Debug, Default)]
pub struct MultiSnapshot {
    pub now_us: u64,
    pub delivered_bytes: u64,
    pub total_bytes: u64,
    pub done: bool,
    /// Per path: (link currently up, scheduler thinks alive, data packets sent so far).
    pub paths: Vec<(bool, bool, u64)>,
}

/// A steppable multipath simulation (virtual time): one fountain sender spreading a bulk
/// transfer over several simulated links, which can be taken down and brought back live.
pub struct MultiSim {
    tx: Sender,
    rx: Receiver,
    fwd: Vec<LinkModel>,
    rev: Vec<LinkModel>,
    specs: Vec<PathSpec>,
    down: Vec<bool>,
    sched: PathScheduler,
    heap: BinaryHeap<Reverse<Ev>>,
    seq: u64,
    now: u64,
    pushed: u32,
    delivered: u32,
    total: u32,
    bytes: u64,
    ss: usize,
    wire: u64,
    per_path: Vec<u64>,
    verified: bool,
    last_delivery: u64,
    max_gap: u64,
    completion: Option<u64>,
    buf: Vec<u8>,
    sym: Vec<u8>,
}

impl MultiSim {
    pub fn new(cfg: Config, paths: &[PathSpec], bytes: u64) -> Self {
        let ss = cfg.symbol_size;
        MultiSim {
            tx: Sender::new(cfg.clone(), 0),
            rx: Receiver::new(cfg, 0),
            fwd: paths.iter().map(|p| LinkModel::new(p.fwd.clone())).collect(),
            rev: paths.iter().map(|p| LinkModel::new(p.rev.clone())).collect(),
            specs: paths.to_vec(),
            down: vec![false; paths.len()],
            sched: PathScheduler::new(paths.len(), 0),
            heap: BinaryHeap::new(),
            seq: 0, now: 0, pushed: 0, delivered: 0,
            total: bytes.div_ceil(ss as u64) as u32,
            bytes, ss, wire: 0,
            per_path: vec![0; paths.len()],
            verified: true, last_delivery: 0, max_gap: 0, completion: None,
            buf: Vec::with_capacity(2048), sym: vec![0u8; ss],
        }
    }

    pub fn now_us(&self) -> u64 { self.now }
    pub fn is_done(&self) -> bool { self.completion.is_some() }

    /// Take path `i` down (100% loss both ways) or bring it back.
    pub fn set_path_down(&mut self, i: usize, down: bool) {
        if i >= self.down.len() || self.down[i] == down { return; }
        self.down[i] = down;
        let (f, r) = (&self.specs[i].fwd, &self.specs[i].rev);
        if down {
            self.fwd[i].set_config(LinkConfig { loss: 1.0, ..f.clone() });
            self.rev[i].set_config(LinkConfig { loss: 1.0, ..r.clone() });
        } else {
            self.fwd[i].set_config(f.clone());
            self.rev[i].set_config(r.clone());
        }
    }

    fn step_io(&mut self) {
        let now = self.now;
        for (i, p) in self.specs.iter().enumerate() {
            if let Some(t) = p.cut_at_us { if now >= t && !self.down[i] {
                self.down[i] = true;
                self.fwd[i].set_config(LinkConfig { loss: 1.0, ..p.fwd.clone() });
                self.rev[i].set_config(LinkConfig { loss: 1.0, ..p.rev.clone() });
            } }
        }
        while self.pushed < self.total && self.tx.can_push() { payload::fill_bulk(self.pushed, &mut self.sym); self.tx.push(now, &self.sym); self.pushed += 1; }
        if self.pushed >= self.total { self.tx.finish(now); }
        for _ in 0..256 {
            let Some(info) = self.tx.poll_transmit(now, &mut self.buf) else { break };
            let path = if info.kind == crate::TxKind::Ctrl { 0 } else { self.sched.pick(now) } as usize;
            if self.sched.take_changed() { self.tx.on_path_change(now, self.sched.alive_rate_bps(self.buf.len() + 28) as u64); self.tx.queue_repairs(self.sched.take_stranded()); }
            stamp_path(&mut self.buf, path as u8);
            self.wire += self.buf.len() as u64 + 28;
            self.per_path[path] += 1;
            if let Fate::Deliver { at_us } = self.fwd[path].offer(now, self.buf.len() + 28) {
                self.seq += 1;
                self.heap.push(Reverse(Ev { at: at_us, seq: self.seq, to_rx: true, bytes: self.buf.clone() }));
            }
        }
        while self.rx.poll_transmit(now, &mut self.buf) {
            // Feedback is tiny: copy it onto every path so one dead path never blinds the sender.
            for i in 0..self.rev.len() {
                let mut b = self.buf.clone();
                stamp_path(&mut b, i as u8);
                if let Fate::Deliver { at_us } = self.rev[i].offer(now, b.len() + 28) {
                    self.seq += 1;
                    self.heap.push(Reverse(Ev { at: at_us, seq: self.seq, to_rx: false, bytes: b }));
                }
            }
        }
        while let Some((idx, d)) = self.rx.pop_delivered() {
            if !payload::check_bulk(idx, &d) { self.verified = false; }
            if self.delivered > 0 { self.max_gap = self.max_gap.max(now - self.last_delivery); }
            self.last_delivery = now;
            self.delivered += 1;
            if self.delivered >= self.total && self.completion.is_none() { self.completion = Some(now); }
        }
    }

    /// Run until virtual time `t_us` (or completion).
    pub fn advance_to(&mut self, t_us: u64) {
        let mut stuck = 0u32;
        while self.now < t_us && self.completion.is_none() {
            self.step_io();
            let mut next = t_us;
            if let Some(Reverse(e)) = self.heap.peek() { next = next.min(e.at); }
            if let Some(w) = self.tx.next_wakeup() { next = next.min(w); }
            if let Some(w) = self.rx.next_wakeup() { next = next.min(w); }
            for (i, p) in self.specs.iter().enumerate() { if let Some(t) = p.cut_at_us { if !self.down[i] { next = next.min(t); } } }
            if next <= self.now { stuck += 1; if stuck > 4 { next = self.now + 50; stuck = 0; } else { next = self.now; } } else { stuck = 0; }
            self.now = next.min(t_us.max(self.now));
            while let Some(Reverse(e)) = self.heap.peek() {
                if e.at > self.now { break; }
                let Reverse(e) = self.heap.pop().unwrap();
                if e.to_rx { self.rx.on_packet(self.now, &e.bytes); } else {
                    if let Ok((h, body)) = Header::parse(&e.bytes) {
                        if h.ptype == PacketType::Feedback {
                            if let Ok(fb) = Feedback::parse(body) { self.sched.on_feedback(self.now, &fb.paths); self.tx.set_rtt_hint(self.sched.max_rtt_us()); }
                        }
                    }
                    self.tx.on_packet(self.now, &e.bytes);
                }
            }
        }
        if self.completion.is_none() { self.step_io(); }
    }

    pub fn snapshot(&self) -> MultiSnapshot {
        let st = self.sched.status();
        MultiSnapshot {
            now_us: self.now,
            delivered_bytes: (self.delivered as u64 * self.ss as u64).min(self.bytes),
            total_bytes: self.bytes,
            done: self.completion.is_some(),
            paths: (0..self.specs.len()).map(|i| (!self.down[i], st.get(i).map(|x| x.0).unwrap_or(true), self.per_path[i])).collect(),
        }
    }

    pub fn result(&self) -> MultiResult {
        let completion_us = self.completion.unwrap_or(self.now);
        MultiResult {
            completed: self.completion.is_some(),
            verified: self.verified && self.completion.is_some(),
            completion_us,
            goodput_bps: if completion_us > 0 { (self.total as u64 * self.ss as u64).min(self.bytes) as f64 * 8e6 / completion_us as f64 } else { 0.0 },
            overhead: self.wire as f64 / self.bytes.max(1) as f64 - 1.0,
            max_gap_us: self.max_gap,
            per_path_sent: self.per_path.clone(),
            per_path_drops: self.fwd.iter().map(|l| { let st = l.stats(); (st.dropped_queue, st.dropped_random + st.dropped_outage) }).collect(),
            sender: self.tx.stats(),
        }
    }
}

/// Simulate a bulk transfer of `bytes` over all `paths` at once.
pub fn run_multipath(cfg: Config, paths: &[PathSpec], bytes: u64, max_time_us: u64) -> MultiResult {
    let mut sim = MultiSim::new(cfg, paths, bytes);
    while !sim.is_done() && sim.now_us() < max_time_us {
        let t = (sim.now_us() + 100_000).min(max_time_us);
        sim.advance_to(t);
    }
    sim.result()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CcKind, Mode};

    fn wifi() -> PathSpec { PathSpec { fwd: LinkConfig { loss: 0.03, burst: 2.0, delay_us: 25_000, rate_bps: 20_000_000, seed: 1, ..Default::default() }, rev: LinkConfig { delay_us: 25_000, seed: 2, ..Default::default() }, cut_at_us: None } }
    fn cell() -> PathSpec { PathSpec { fwd: LinkConfig { loss: 0.01, delay_us: 45_000, rate_bps: 10_000_000, seed: 3, ..Default::default() }, rev: LinkConfig { delay_us: 45_000, seed: 4, ..Default::default() }, cut_at_us: None } }
    fn cfg() -> Config { Config { mode: Mode::Fountain, cc: CcKind::Model, ..Default::default() } }

    #[test]
    fn two_paths_beat_either_alone_and_verify() {
        let a = run_multipath(cfg(), &[wifi()], 10_000_000, 120_000_000);
        let ab = run_multipath(cfg(), &[wifi(), cell()], 10_000_000, 120_000_000);
        assert!(a.verified && ab.verified);
        assert!(ab.goodput_bps > a.goodput_bps * 1.2, "multipath {:.1} vs single {:.1}", ab.goodput_bps / 1e6, a.goodput_bps / 1e6);
        assert!(ab.per_path_sent[1] > 0);
    }

    #[test]
    fn survives_a_path_dying_mid_transfer() {
        let mut w = wifi();
        w.cut_at_us = Some(1_500_000);
        let r = run_multipath(cfg(), &[w, cell()], 10_000_000, 120_000_000);
        assert!(r.verified, "transfer must complete over the surviving path");
        assert!(r.max_gap_us < 1_000_000, "gap {} ms", r.max_gap_us / 1000);
    }
}
