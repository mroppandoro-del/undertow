//! ut-impair: a deliberately bad link (loss, bursts, delay, jitter, bottleneck queue) as a pure
//! model, plus a real UDP relay that applies it.
//!
//! [`LinkModel`] is sans-I/O: time is always passed in, so the same model drives both the
//! virtual-time simulator and the real [`Relay`]. Every random decision comes from a private
//! splitmix64 generator seeded from [`LinkConfig::seed`], so a given seed and call sequence always
//! produces the same fates.
#![warn(missing_docs)]
mod relay;
pub use relay::Relay;

/// Parameters of one direction of an impaired link.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkConfig {
    /// Long-run random loss probability, 0.0..=1.0 (non-congestion loss).
    pub loss: f64,
    /// Mean loss-burst length in packets; `<= 1.0` means independent (Bernoulli) loss.
    pub burst: f64,
    /// One-way propagation delay in microseconds.
    pub delay_us: u64,
    /// Extra delay, uniform in `[0, jitter_us]` microseconds.
    pub jitter_us: u64,
    /// If false, arrivals are forced monotonic (FIFO); if true, jitter may reorder packets.
    pub reorder: bool,
    /// Bottleneck rate in bits per second; 0 = unlimited.
    pub rate_bps: u64,
    /// Drop-tail queue capacity in bytes; 0 = auto: `max(2 * rate * delay * 2 / 8, 64 KiB)`.
    pub queue_bytes: usize,
    /// Seed of the model's private PRNG (used when the model is created).
    pub seed: u64,
}

impl Default for LinkConfig {
    /// loss 0, burst 1, delay 10 ms, jitter 0, reorder false, rate unlimited, auto queue, seed 1.
    fn default() -> Self {
        LinkConfig {
            loss: 0.0,
            burst: 1.0,
            delay_us: 10_000,
            jitter_us: 0,
            reorder: false,
            rate_bps: 0,
            queue_bytes: 0,
            seed: 1,
        }
    }
}

impl LinkConfig {
    /// Effective drop-tail capacity in bytes: `queue_bytes`, or when that is 0,
    /// `max(2 * rate_bps * delay_s * 2 / 8, 64 KiB)` (twice the bandwidth-delay product of the
    /// round trip `2 * delay`).
    pub fn queue_capacity(&self) -> usize {
        if self.queue_bytes > 0 {
            return self.queue_bytes;
        }
        let auto = (self.rate_bps as u128) * (self.delay_us as u128) * 4 / 8_000_000;
        let auto = usize::try_from(auto).unwrap_or(usize::MAX);
        auto.max(64 * 1024)
    }
}

/// Why a packet was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// Random (non-congestion) loss from the Bernoulli or Gilbert channel.
    Random,
    /// The bottleneck's drop-tail queue was full.
    QueueFull,
    /// Extra loss inside an outage ("microwave") interval.
    Outage,
}

/// What happens to an offered packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// The packet is lost.
    Drop(DropReason),
    /// The packet arrives at the far end at `at_us` (same clock as `now_us`).
    Deliver {
        /// Arrival time in microseconds.
        at_us: u64,
    },
}

/// Cumulative counters of a [`LinkModel`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkStats {
    /// Packets offered.
    pub offered: u64,
    /// Packets delivered.
    pub delivered: u64,
    /// Packets dropped by random loss.
    pub dropped_random: u64,
    /// Packets dropped because the bottleneck queue was full.
    pub dropped_queue: u64,
    /// Packets dropped by an outage.
    pub dropped_outage: u64,
    /// Bytes offered.
    pub bytes_offered: u64,
    /// Bytes delivered.
    pub bytes_delivered: u64,
    /// Bottleneck queueing delay seen by the most recently offered packet (0 if unlimited).
    pub last_queue_delay_us: u64,
}

/// Picoseconds per microsecond: the bottleneck clock runs in picoseconds so that fractional
/// serialization times (e.g. 1200 B at 7 Mbit/s = 1371.43 us) do not accumulate rounding drift.
const PS_PER_US: u128 = 1_000_000;
/// `8 bits * 1e12 ps/s`: serialization time in ps = len * BIT_PS / rate_bps.
const BIT_PS: u128 = 8_000_000_000_000;

/// splitmix64: tiny, fast, statistically solid PRNG; private to this crate.
#[derive(Clone, Debug)]
struct Prng {
    state: u64,
}

impl Prng {
    fn new(seed: u64) -> Self {
        Prng { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1) with 53 bits of precision.
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// True with probability `p` (p <= 0 or NaN: never, consuming no randomness; p >= 1: always).
    fn chance(&mut self, p: f64) -> bool {
        if p.is_nan() || p <= 0.0 {
            false
        } else if p >= 1.0 {
            true
        } else {
            self.next_f64() < p
        }
    }

    /// Uniform integer in [0, n] inclusive (multiply-shift; bias < 2^-64 * n).
    fn upto(&mut self, n: u64) -> u64 {
        if n == 0 {
            return 0;
        }
        let range = n as u128 + 1;
        ((self.next_u64() as u128 * range) >> 64) as u64
    }
}

/// Random-loss channel: Bernoulli for `burst <= 1`, else a two-state Gilbert channel.
#[derive(Clone, Debug, Default)]
struct LossChannel {
    /// Gilbert state: true while in Bad (every packet lost).
    bad: bool,
}

impl LossChannel {
    /// Decide whether the next packet is lost under `loss`/`burst`.
    ///
    /// Gilbert: the state transitions first, then the packet is lost iff the state is Bad.
    /// P(Bad->Good) = 1/burst and P(Good->Bad) = loss / (burst * (1 - loss)), giving stationary
    /// loss `loss` and geometric loss bursts of mean `burst`. If that P(Good->Bad) would exceed 1
    /// (very high loss with short bursts) it is clamped to 1 and the achieved loss is
    /// `burst / (burst + 1)` instead.
    fn lose(&mut self, rng: &mut Prng, loss: f64, burst: f64) -> bool {
        if loss.is_nan() || loss <= 0.0 {
            self.bad = false;
            return false;
        }
        if loss >= 1.0 {
            self.bad = true;
            return true;
        }
        if burst.is_nan() || burst <= 1.0 {
            self.bad = false;
            return rng.chance(loss);
        }
        if self.bad {
            if rng.chance(1.0 / burst) {
                self.bad = false;
            }
        } else {
            let p_gb = (loss / (burst * (1.0 - loss))).min(1.0);
            if rng.chance(p_gb) {
                self.bad = true;
            }
        }
        self.bad
    }
}

/// One scheduled outage: extra loss `loss` for packets offered in `[from_us, until_us)`.
#[derive(Clone, Copy, Debug)]
struct Outage {
    from_us: u64,
    until_us: u64,
    loss: f64,
}

/// Cap on remembered outage intervals (oldest are forgotten beyond this).
const MAX_OUTAGES: usize = 256;

/// A deterministic model of one direction of a bad link: bottleneck queue, outages, random
/// (optionally bursty) loss, delay and jitter.
pub struct LinkModel {
    cfg: LinkConfig,
    rng: Prng,
    channel: LossChannel,
    outages: Vec<Outage>,
    /// When the bottleneck finishes serializing everything accepted so far (picoseconds).
    next_free_ps: u128,
    /// Latest arrival handed out (for FIFO enforcement).
    last_arrival_us: u64,
    stats: LinkStats,
}

impl LinkModel {
    /// Create a model; the PRNG is seeded from `cfg.seed`.
    pub fn new(cfg: LinkConfig) -> Self {
        LinkModel {
            rng: Prng::new(cfg.seed),
            cfg,
            channel: LossChannel::default(),
            outages: Vec::new(),
            next_free_ps: 0,
            last_arrival_us: 0,
            stats: LinkStats::default(),
        }
    }

    /// Current configuration.
    pub fn config(&self) -> &LinkConfig {
        &self.cfg
    }

    /// Change parameters live; queue state and RNG continue.
    ///
    /// The PRNG is *not* reseeded (a changed `seed` only matters for new models), the bottleneck
    /// backlog keeps draining at the new rate, the Gilbert state carries over, FIFO ordering is
    /// preserved across the change, and scheduled outages stay in place.
    pub fn set_config(&mut self, cfg: LinkConfig) {
        self.cfg = cfg;
    }

    /// Extra loss probability `loss` applied to packets offered in `[from_us, until_us)`
    /// ("microwave"). Overlapping outages combine as independent losses. Intervals that have
    /// ended are forgotten once a later packet is offered (offers are expected in
    /// non-decreasing time).
    pub fn outage(&mut self, from_us: u64, until_us: u64, loss: f64) {
        if until_us <= from_us || loss.is_nan() || loss <= 0.0 {
            return;
        }
        if self.outages.len() >= MAX_OUTAGES {
            self.outages.remove(0);
        }
        self.outages.push(Outage { from_us, until_us, loss: loss.min(1.0) });
    }

    /// Decide the fate of a packet of `len` bytes offered at `now_us`. Deterministic for a given
    /// seed and sequence of calls.
    ///
    /// Order: bottleneck queue (drop-tail), outage loss, random loss, then delay + jitter with
    /// FIFO enforcement unless `reorder`.
    pub fn offer(&mut self, now_us: u64, len: usize) -> Fate {
        self.stats.offered += 1;
        self.stats.bytes_offered = self.stats.bytes_offered.saturating_add(len as u64);

        let depart_us = match self.bottleneck(now_us, len) {
            Some(d) => d,
            None => {
                self.stats.dropped_queue += 1;
                return Fate::Drop(DropReason::QueueFull);
            }
        };

        let outage_loss = self.outage_loss(now_us);
        if outage_loss > 0.0 && self.rng.chance(outage_loss) {
            self.stats.dropped_outage += 1;
            return Fate::Drop(DropReason::Outage);
        }

        if self.channel.lose(&mut self.rng, self.cfg.loss, self.cfg.burst) {
            self.stats.dropped_random += 1;
            return Fate::Drop(DropReason::Random);
        }

        let jitter = self.rng.upto(self.cfg.jitter_us);
        let mut at_us = depart_us.saturating_add(self.cfg.delay_us).saturating_add(jitter);
        if !self.cfg.reorder {
            at_us = at_us.max(self.last_arrival_us);
        }
        self.last_arrival_us = self.last_arrival_us.max(at_us);

        self.stats.delivered += 1;
        self.stats.bytes_delivered = self.stats.bytes_delivered.saturating_add(len as u64);
        Fate::Deliver { at_us }
    }

    /// Cumulative counters.
    pub fn stats(&self) -> LinkStats {
        self.stats
    }

    /// Step 1: drop-tail bottleneck. Returns the departure time, or None if the queue is full.
    fn bottleneck(&mut self, now_us: u64, len: usize) -> Option<u64> {
        let rate = self.cfg.rate_bps as u128;
        let now_ps = now_us as u128 * PS_PER_US;
        if rate == 0 {
            self.stats.last_queue_delay_us = 0;
            return Some(now_us);
        }
        let start_ps = now_ps.max(self.next_free_ps);
        let queue_delay_ps = start_ps - now_ps;
        self.stats.last_queue_delay_us = u64::try_from(queue_delay_ps / PS_PER_US).unwrap_or(u64::MAX);

        let queued_bytes = queue_delay_ps * rate / BIT_PS;
        if queued_bytes + len as u128 > self.cfg.queue_capacity() as u128 {
            return None;
        }
        let depart_ps = start_ps + len as u128 * BIT_PS / rate;
        self.next_free_ps = depart_ps;
        Some(u64::try_from(depart_ps / PS_PER_US).unwrap_or(u64::MAX))
    }

    /// Step 2 helper: combined outage loss probability at `now_us` (forgets ended outages).
    fn outage_loss(&mut self, now_us: u64) -> f64 {
        if self.outages.is_empty() {
            return 0.0;
        }
        self.outages.retain(|o| o.until_us > now_us);
        let mut pass = 1.0;
        for o in self.outages.iter().filter(|o| o.from_us <= now_us) {
            pass *= 1.0 - o.loss;
        }
        1.0 - pass
    }
}
