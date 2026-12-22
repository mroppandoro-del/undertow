//! Deterministic virtual-time simulator: a Sender and a Receiver joined by two LinkModels.
use crate::payload;
use crate::{Config, Receiver, ReceiverStats, Sender, SenderStats, TxKind};
use ut_impair::{DropReason, Fate, LinkConfig, LinkModel, LinkStats};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

pub enum Workload { Bulk { bytes: u64 }, Messages { hz: u32, size: usize, count: u32 } }

pub struct SimConfig {
    pub cfg: Config,
    pub fwd: LinkConfig,
    pub rev: LinkConfig,
    pub workload: Workload,
    pub max_time_us: u64,
}

#[derive(Clone, Debug, Default)]
pub struct SimResult {
    pub completed: bool,
    pub completion_us: u64,
    pub goodput_bps: f64,
    pub wire_bytes: u64,
    pub delivered_bytes: u64,
    pub overhead: f64,
    pub msg_latency_us: Vec<u64>,
    pub deadline_misses: u32,
    pub verified: bool,
    pub sender: SenderStats,
    pub receiver: ReceiverStats,
}

#[derive(Clone, Copy, Debug)]
pub struct PacketEvent {
    pub kind: TxKind,
    pub forward: bool,
    pub tx_us: u64,
    pub rx_us: Option<u64>,
    pub drop: Option<DropReason>,
    pub sym_idx: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub now_us: u64,
    pub sender: SenderStats,
    pub receiver: ReceiverStats,
    pub link: LinkStats,
    pub delivered_bytes: u64,
    pub total_bytes: u64,
    pub last_msg_delivered: Option<u32>,
    pub last_msg_sent: Option<u32>,
    pub lat_p50_us: u64,
    pub lat_p99_us: u64,
    pub deadline_misses: u32,
    pub stalls: u32,
    pub last_delivery_us: u64,
    pub goodput_bps: f64,
    pub done: bool,
}

/// A packet in flight: (arrival time, tie-break seq, to_receiver, bytes).
struct InFlight { at: u64, seq: u64, to_rx: bool, bytes: Vec<u8> }
impl PartialEq for InFlight { fn eq(&self, o: &Self) -> bool { (self.at, self.seq) == (o.at, o.seq) } }
impl Eq for InFlight {}
impl PartialOrd for InFlight { fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(o)) } }
impl Ord for InFlight { fn cmp(&self, o: &Self) -> std::cmp::Ordering { (self.at, self.seq).cmp(&(o.at, o.seq)) } }

pub fn run(sc: &SimConfig) -> SimResult {
    let copy = SimConfig {
        cfg: sc.cfg.clone(),
        fwd: sc.fwd.clone(),
        rev: sc.rev.clone(),
        workload: match sc.workload {
            Workload::Bulk { bytes } => Workload::Bulk { bytes },
            Workload::Messages { hz, size, count } => Workload::Messages { hz, size, count },
        },
        max_time_us: sc.max_time_us,
    };
    let mut sim = Sim::new(copy);
    let step = 100_000;
    while !sim.is_done() && sim.now_us() < sc.max_time_us {
        let t = (sim.now_us() + step).min(sc.max_time_us);
        sim.advance_to(t);
    }
    sim.result()
}

pub struct Sim {
    sc: SimConfig,
    now: u64,
    sender: Sender,
    receiver: Receiver,
    fwd: LinkModel,
    rev: LinkModel,
    heap: BinaryHeap<Reverse<InFlight>>,
    seq: u64,
    buf: Vec<u8>,
    // workload
    total_symbols: u32,
    total_bytes: u64,
    pushed: u32,
    backlog: VecDeque<(u32, u64)>,
    next_msg: u32,
    msg_hz: u32,
    msg_count: u32,
    // results
    wire_bytes: u64,
    delivered_bytes: u64,
    delivered_syms: u32,
    verified: bool,
    completion_us: Option<u64>,
    lat: Vec<u64>,
    recent_lat: VecDeque<(u64, u64)>,
    recent_bytes: VecDeque<(u64, u64)>,
    misses: u32,
    stalls: u32,
    last_delivery: u64,
    last_msg_delivered: Option<u32>,
    events: VecDeque<PacketEvent>,
}

impl Sim {
    pub fn new(sc: SimConfig) -> Self {
        let ss = sc.cfg.symbol_size as u64;
        let (total_symbols, total_bytes, msg_hz, msg_count) = match sc.workload {
            Workload::Bulk { bytes } => (bytes.div_ceil(ss) as u32, bytes, 0, 0),
            Workload::Messages { hz, size: _, count } => (count, count as u64 * ss, hz.max(1), count),
        };
        Sim {
            sender: Sender::new(sc.cfg.clone(), 0),
            receiver: Receiver::new(sc.cfg.clone(), 0),
            fwd: LinkModel::new(sc.fwd.clone()),
            rev: LinkModel::new(sc.rev.clone()),
            sc,
            now: 0,
            heap: BinaryHeap::new(),
            seq: 0,
            buf: Vec::with_capacity(2048),
            total_symbols,
            total_bytes,
            pushed: 0,
            backlog: VecDeque::new(),
            next_msg: 0,
            msg_hz,
            msg_count,
            wire_bytes: 0,
            delivered_bytes: 0,
            delivered_syms: 0,
            verified: true,
            completion_us: None,
            lat: Vec::new(),
            recent_lat: VecDeque::new(),
            recent_bytes: VecDeque::new(),
            misses: 0,
            stalls: 0,
            last_delivery: 0,
            last_msg_delivered: None,
            events: VecDeque::new(),
        }
    }

    fn is_messages(&self) -> bool { self.msg_hz > 0 }

    pub fn now_us(&self) -> u64 { self.now }

    fn record(&mut self, ev: PacketEvent) {
        if self.events.len() >= 4096 { self.events.pop_front(); }
        self.events.push_back(ev);
    }

    fn feed_app(&mut self) {
        let ss = self.sc.cfg.symbol_size;
        let mut sym = vec![0u8; ss];
        if self.is_messages() {
            while self.next_msg < self.msg_count && (self.next_msg as u64 * 1_000_000 / self.msg_hz as u64) <= self.now {
                let created = self.next_msg as u64 * 1_000_000 / self.msg_hz as u64;
                self.backlog.push_back((self.next_msg, created));
                self.next_msg += 1;
            }
            while self.sender.can_push() {
                let Some((m, created)) = self.backlog.pop_front() else { break };
                payload::write_msg(m, created, &mut sym);
                self.sender.push(self.now, &sym);
                self.pushed += 1;
            }
        } else {
            while self.pushed < self.total_symbols && self.sender.can_push() {
                payload::fill_bulk(self.pushed, &mut sym);
                self.sender.push(self.now, &sym);
                self.pushed += 1;
            }
        }
        if self.pushed >= self.total_symbols { self.sender.finish(self.now); }
    }

    fn next_msg_time(&self) -> Option<u64> {
        if self.is_messages() && self.next_msg < self.msg_count {
            Some(self.next_msg as u64 * 1_000_000 / self.msg_hz as u64)
        } else { None }
    }

    fn deliver_app(&mut self) {
        let deadline = self.sc.cfg.deadline_us.unwrap_or(100_000);
        while let Some((idx, data)) = self.receiver.pop_delivered() {
            let pending = self.delivered_syms < self.total_symbols;
            if pending && self.delivered_syms > 0 && self.now.saturating_sub(self.last_delivery) > 100_000 { self.stalls += 1; }
            self.last_delivery = self.now;
            self.delivered_syms += 1;
            let useful = if self.is_messages() {
                if let Some((m, created)) = payload::read_msg(&data) {
                    let l = self.now.saturating_sub(created);
                    self.lat.push(l);
                    self.recent_lat.push_back((self.now, l));
                    if l > deadline { self.misses += 1; }
                    self.last_msg_delivered = Some(m);
                    if m != idx { self.verified = false; }
                } else { self.verified = false; }
                data.len() as u64
            } else {
                if !payload::check_bulk(idx, &data) { self.verified = false; }
                let remaining = self.total_bytes - self.delivered_bytes.min(self.total_bytes);
                (data.len() as u64).min(remaining)
            };
            self.delivered_bytes += useful;
            self.recent_bytes.push_back((self.now, useful));
            if self.delivered_syms >= self.total_symbols && self.completion_us.is_none() {
                self.completion_us = Some(self.now);
            }
        }
        while let Some(&(t, _)) = self.recent_lat.front() { if self.now - t > 2_000_000 { self.recent_lat.pop_front(); } else { break; } }
        while let Some(&(t, _)) = self.recent_bytes.front() { if self.now - t > 1_000_000 { self.recent_bytes.pop_front(); } else { break; } }
    }

    fn send_packets(&mut self) {
        for _ in 0..256 {
            let mut buf = std::mem::take(&mut self.buf);
            let info = self.sender.poll_transmit(self.now, &mut buf);
            let Some(info) = info else { self.buf = buf; break };
            self.wire_bytes += buf.len() as u64 + 28;
            let fate = self.fwd.offer(self.now, buf.len() + 28);
            let (rx, drop) = match fate {
                Fate::Deliver { at_us } => (Some(at_us), None),
                Fate::Drop(r) => (None, Some(r)),
            };
            if info.kind != TxKind::Ctrl {
                self.record(PacketEvent { kind: info.kind, forward: true, tx_us: self.now, rx_us: rx, drop, sym_idx: info.sym_idx });
            }
            if let Some(at) = rx {
                self.seq += 1;
                self.heap.push(Reverse(InFlight { at, seq: self.seq, to_rx: true, bytes: buf.clone() }));
            }
            self.buf = buf;
        }
        for _ in 0..64 {
            let mut buf = std::mem::take(&mut self.buf);
            if !self.receiver.poll_transmit(self.now, &mut buf) { self.buf = buf; break; }
            let fate = self.rev.offer(self.now, buf.len() + 28);
            if let Fate::Deliver { at_us } = fate {
                self.seq += 1;
                self.heap.push(Reverse(InFlight { at: at_us, seq: self.seq, to_rx: false, bytes: buf.clone() }));
            }
            self.buf = buf;
        }
    }

    /// Run the event loop until virtual time t_us.
    pub fn advance_to(&mut self, t_us: u64) {
        let mut same_time_iters = 0u32;
        loop {
            self.feed_app();
            self.send_packets();
            self.deliver_app();
            let mut next = t_us;
            if let Some(Reverse(f)) = self.heap.peek() { next = next.min(f.at); }
            if let Some(w) = self.sender.next_wakeup() { next = next.min(w); }
            if let Some(w) = self.receiver.next_wakeup() { next = next.min(w); }
            if let Some(w) = self.next_msg_time() { next = next.min(w); }
            if next <= self.now {
                same_time_iters += 1;
                if same_time_iters > 4 { next = self.now + 50; same_time_iters = 0; }
                else { next = self.now; }
            } else { same_time_iters = 0; }
            if next > t_us { self.now = t_us; break; }
            self.now = next;
            while let Some(Reverse(f)) = self.heap.peek() {
                if f.at > self.now { break; }
                let Reverse(f) = self.heap.pop().unwrap();
                if f.to_rx { self.receiver.on_packet(self.now, &f.bytes); } else { self.sender.on_packet(self.now, &f.bytes); }
            }
            if self.now >= t_us {
                self.feed_app();
                self.send_packets();
                self.deliver_app();
                break;
            }
        }
    }

    pub fn set_link(&mut self, fwd: LinkConfig, rev: LinkConfig) {
        self.fwd.set_config(fwd);
        self.rev.set_config(rev);
    }

    pub fn outage(&mut self, duration_us: u64, loss: f64) {
        self.fwd.outage(self.now, self.now + duration_us, loss);
    }

    fn percentile(v: &mut [u64], p: f64) -> u64 {
        if v.is_empty() { return 0; }
        v.sort_unstable();
        v[((v.len() - 1) as f64 * p).round() as usize]
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut lats: Vec<u64> = self.recent_lat.iter().map(|x| x.1).collect();
        let p50 = Self::percentile(&mut lats, 0.5);
        let p99 = Self::percentile(&mut lats, 0.99);
        let bytes: u64 = self.recent_bytes.iter().map(|x| x.1).sum();
        let span = self.now.min(1_000_000).max(1);
        Snapshot {
            now_us: self.now,
            sender: self.sender.stats(),
            receiver: self.receiver.stats(),
            link: self.fwd.stats(),
            delivered_bytes: self.delivered_bytes,
            total_bytes: self.total_bytes,
            last_msg_delivered: self.last_msg_delivered,
            last_msg_sent: if self.next_msg > 0 { Some(self.next_msg - 1) } else { None },
            lat_p50_us: p50,
            lat_p99_us: p99,
            deadline_misses: self.misses,
            stalls: self.stalls,
            last_delivery_us: self.last_delivery,
            goodput_bps: bytes as f64 * 8.0 * 1e6 / span as f64,
            done: self.is_done(),
        }
    }

    pub fn drain_events(&mut self) -> Vec<PacketEvent> {
        self.events.drain(..).collect()
    }

    pub fn is_done(&self) -> bool {
        self.completion_us.is_some() && self.delivered_syms >= self.total_symbols
    }

    pub fn result(&self) -> SimResult {
        let completion = self.completion_us.unwrap_or(self.now);
        let delivered = self.delivered_bytes;
        SimResult {
            completed: self.is_done(),
            completion_us: completion,
            goodput_bps: if completion > 0 { delivered as f64 * 8.0 * 1e6 / completion as f64 } else { 0.0 },
            wire_bytes: self.wire_bytes,
            delivered_bytes: delivered,
            overhead: if delivered > 0 { self.wire_bytes as f64 / delivered as f64 - 1.0 } else { 0.0 },
            msg_latency_us: self.lat.clone(),
            deadline_misses: self.misses,
            verified: self.verified && self.is_done(),
            sender: self.sender.stats(),
            receiver: self.receiver.stats(),
        }
    }
}
