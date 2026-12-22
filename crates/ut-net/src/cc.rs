//! Congestion controllers: Model (BBR-like + CTCP delay backoff), LossBased (Reno-like), Fixed.
//!
//! The controller decides two things: how fast to pace packets (`pacing_bps`) and how many
//! packets may be in flight (`inflight_cap`). Only `LossBased` reacts to loss.

use crate::CcKind;
use std::collections::VecDeque;

const MIN_RATE: f64 = 64_000.0;
const GAINS: [f64; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase { Startup, Drain, ProbeBw }

/// One feedback-driven update.
#[derive(Clone, Copy, Debug, Default)]
pub struct CcSample {
    /// Receiver-measured delivery rate (bits/s), 0 if unknown.
    pub delivery_bps: u64,
    /// RTT sample in microseconds, 0 if none.
    pub rtt_us: u64,
    /// Smoothed RTT after this sample.
    pub srtt_us: u64,
    /// Packets newly acknowledged by this feedback (LossBased growth).
    pub newly_acked: u64,
}

pub struct Cc {
    kind: CcKind,
    mss_bits: f64,
    max_rate: f64,
    floor_bps: f64,
    // Model state
    bw_samples: VecDeque<(u64, f64)>,
    btlbw: f64,
    rtprop_us: u64,
    rtprop_at: u64,
    phase: Phase,
    phase_start: u64,
    cycle_idx: usize,
    full_bw: f64,
    full_bw_rounds: u32,
    last_round_at: u64,
    high_delay_since: Option<u64>,
    backoff_until: u64,
    backoff_factor: f64,
    // LossBased state
    cwnd: f64,
    ssthresh: f64,
    last_loss_at: Option<u64>,
    srtt_us: u64,
}

impl Cc {
    pub fn new(kind: CcKind, initial_rate_bps: u64, max_rate_bps: u64, packet_bytes: usize) -> Self {
        Cc {
            kind,
            mss_bits: (packet_bytes * 8) as f64,
            max_rate: max_rate_bps as f64,
            floor_bps: initial_rate_bps.max(64_000) as f64,
            bw_samples: VecDeque::new(),
            btlbw: initial_rate_bps.max(64_000) as f64,
            rtprop_us: 0,
            rtprop_at: 0,
            phase: Phase::Startup,
            phase_start: 0,
            cycle_idx: 0,
            full_bw: 0.0,
            full_bw_rounds: 0,
            last_round_at: 0,
            high_delay_since: None,
            backoff_until: 0,
            backoff_factor: 1.0,
            cwnd: 10.0,
            ssthresh: f64::INFINITY,
            last_loss_at: None,
            srtt_us: 0,
        }
    }

    fn rtprop(&self) -> u64 {
        if self.rtprop_us == 0 { 100_000 } else { self.rtprop_us }
    }

    /// Feed one feedback sample.
    pub fn on_feedback(&mut self, now: u64, s: CcSample) {
        if s.srtt_us > 0 {
            self.srtt_us = s.srtt_us;
        }
        if s.rtt_us > 0 && (self.rtprop_us == 0 || s.rtt_us <= self.rtprop_us || now.saturating_sub(self.rtprop_at) > 10_000_000) {
            self.rtprop_us = s.rtt_us;
            self.rtprop_at = now;
        }
        match self.kind {
            CcKind::Model => self.model_update(now, s),
            CcKind::LossBased => {
                for _ in 0..s.newly_acked.min(100_000) {
                    if self.cwnd < self.ssthresh { self.cwnd += 1.0 } else { self.cwnd += 1.0 / self.cwnd }
                }
                self.cwnd = self.cwnd.min(100_000.0);
            }
            CcKind::Fixed { .. } => {}
        }
    }

    fn model_update(&mut self, now: u64, s: CcSample) {
        let window = (10 * self.srtt_us.max(1)).max(1_000_000);
        if s.delivery_bps > 0 {
            self.bw_samples.push_back((now, s.delivery_bps as f64));
        }
        while let Some(&(t, _)) = self.bw_samples.front() {
            if now.saturating_sub(t) > window && self.bw_samples.len() > 1 { self.bw_samples.pop_front(); } else { break; }
        }
        let max_bw = self.bw_samples.iter().map(|x| x.1).fold(0.0, f64::max);
        if max_bw > 0.0 {
            // An app-limited flow (a 60 Hz stream) measures only what it sends; never let that
            // shrink the model below the starting rate, or recovery bursts get starved.
            self.btlbw = max_bw.max(self.floor_bps);
        }
        let rt = self.rtprop();
        // Round bookkeeping (one round ~ one rtprop).
        if now.saturating_sub(self.last_round_at) >= rt {
            self.last_round_at = now;
            if self.phase == Phase::Startup {
                if self.btlbw >= self.full_bw * 1.25 {
                    self.full_bw = self.btlbw;
                    self.full_bw_rounds = 0;
                } else {
                    self.full_bw_rounds += 1;
                    if self.full_bw_rounds >= 3 {
                        self.phase = Phase::Drain;
                        self.phase_start = now;
                    }
                }
            }
        }
        match self.phase {
            Phase::Drain if now.saturating_sub(self.phase_start) >= rt => {
                self.phase = Phase::ProbeBw;
                self.phase_start = now;
                self.cycle_idx = 0;
            }
            Phase::ProbeBw if now.saturating_sub(self.phase_start) >= rt => {
                self.cycle_idx = (self.cycle_idx + 1) % GAINS.len();
                self.phase_start = now;
            }
            _ => {}
        }
        // CTCP-style delay backoff: queue growth (not loss) slows us down.
        let srtt = self.srtt_us;
        if srtt > 0 && self.rtprop_us > 0 {
            let thresh = self.rtprop_us + (self.rtprop_us / 4).max(5_000);
            if srtt > thresh {
                let since = *self.high_delay_since.get_or_insert(now);
                if now.saturating_sub(since) >= srtt && now >= self.backoff_until {
                    self.backoff_factor = (self.rtprop_us as f64 / srtt as f64).clamp(0.3, 1.0);
                    self.backoff_until = now + srtt;
                    self.high_delay_since = Some(now);
                }
            } else {
                self.high_delay_since = None;
            }
        }
    }

    /// Forget the path model (bandwidth and minimum RTT) so it is re-learned: used when the set
    /// of paths under a multipath stream changes.
    /// `rate_bps` (if non-zero) seeds the bandwidth estimate, e.g. the surviving paths' rate.
    pub fn reset_model(&mut self, now: u64, rate_bps: u64) {
        self.bw_samples.clear();
        if rate_bps > 0 { self.bw_samples.push_back((now, rate_bps as f64)); }
        self.rtprop_us = 0;
        self.rtprop_at = now;
        self.high_delay_since = None;
        self.backoff_until = 0;
        self.btlbw = (rate_bps as f64).max(self.floor_bps);
    }

    /// LossBased: a loss event (at most one reaction per srtt).
    pub fn on_loss(&mut self, now: u64) {
        if self.kind != CcKind::LossBased { return; }
        let srtt = self.srtt_us.max(1_000);
        if let Some(t) = self.last_loss_at { if now.saturating_sub(t) < srtt { return; } }
        self.last_loss_at = Some(now);
        self.ssthresh = (self.cwnd / 2.0).max(2.0);
        self.cwnd = self.ssthresh;
    }

    /// LossBased: retransmission timeout.
    pub fn on_timeout(&mut self, now: u64) {
        if self.kind != CcKind::LossBased { return; }
        self.ssthresh = (self.cwnd / 2.0).max(2.0);
        self.cwnd = 1.0;
        self.last_loss_at = Some(now);
    }

    fn gain(&self) -> f64 {
        match self.phase { Phase::Startup => 2.0, Phase::Drain => 0.5, Phase::ProbeBw => GAINS[self.cycle_idx] }
    }

    pub fn pacing_bps(&self, now: u64) -> f64 {
        let r = match self.kind {
            CcKind::Fixed { rate_bps } => rate_bps as f64,
            CcKind::Model => {
                let f = if now < self.backoff_until { self.backoff_factor } else { 1.0 };
                self.gain() * self.btlbw * f
            }
            CcKind::LossBased => {
                let srtt = if self.srtt_us == 0 { 100_000 } else { self.srtt_us } as f64;
                1.25 * self.cwnd * self.mss_bits * 1e6 / srtt
            }
        };
        r.clamp(MIN_RATE, self.max_rate)
    }

    /// Maximum packets in flight.
    pub fn inflight_cap(&self) -> u64 {
        match self.kind {
            CcKind::Fixed { .. } => u64::MAX,
            CcKind::Model => {
                // Floor the RTT at 10 ms so a near-zero loopback RTT cannot shrink the window to nothing.
                let bdp = 2.0 * self.btlbw * self.rtprop().max(10_000) as f64 / 1e6 / self.mss_bits;
                bdp as u64 + 4
            }
            CcKind::LossBased => self.cwnd.max(1.0) as u64,
        }
    }

    /// Estimated bottleneck bandwidth (bits/s); for non-model controllers, the pacing rate.
    pub fn btlbw_bps(&self) -> f64 {
        match self.kind { CcKind::Model => self.btlbw, _ => self.pacing_bps(0) }
    }

    pub fn cwnd_pkts(&self) -> u64 {
        match self.kind { CcKind::LossBased => self.cwnd as u64, _ => self.inflight_cap() }
    }
}
