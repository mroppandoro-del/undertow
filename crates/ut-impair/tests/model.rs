//! LinkModel behaviour tests (pure, virtual time, deterministic).
use ut_impair::{DropReason, Fate, LinkConfig, LinkModel};

fn lossy(loss: f64, burst: f64, seed: u64) -> LinkConfig {
    LinkConfig { loss, burst, delay_us: 1_000, seed, ..LinkConfig::default() }
}

/// Tiny xorshift64* for generating test traffic patterns (independent of the model's PRNG).
struct TestRng(u64);
impl TestRng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Measured (loss fraction, mean loss-run length) over `n` offers.
fn measure_loss(cfg: LinkConfig, n: u64) -> (f64, f64) {
    let mut m = LinkModel::new(cfg);
    let (mut lost, mut runs, mut in_run) = (0u64, 0u64, false);
    for i in 0..n {
        match m.offer(i * 100, 1000) {
            Fate::Drop(DropReason::Random) => {
                lost += 1;
                if !in_run {
                    runs += 1;
                    in_run = true;
                }
            }
            Fate::Drop(other) => panic!("unexpected drop reason {other:?}"),
            Fate::Deliver { .. } => in_run = false,
        }
    }
    let s = m.stats();
    assert_eq!(s.offered, n);
    assert_eq!(s.dropped_random, lost);
    assert_eq!(s.delivered + s.dropped_random, n);
    (lost as f64 / n as f64, lost as f64 / runs.max(1) as f64)
}

#[test]
fn defaults_match_spec() {
    let c = LinkConfig::default();
    assert_eq!(c.loss, 0.0);
    assert_eq!(c.burst, 1.0);
    assert_eq!(c.delay_us, 10_000);
    assert_eq!(c.jitter_us, 0);
    assert!(!c.reorder);
    assert_eq!(c.rate_bps, 0);
    assert_eq!(c.queue_bytes, 0);
    assert_eq!(c.seed, 1);
}

/// Stationary loss within +-0.3 pp and mean burst within 10% over 1e6 offers.
/// For burst <= 1 (Bernoulli) the expected mean run of consecutive losses is 1 / (1 - loss).
#[test]
fn random_loss_and_burst_match_config() {
    const N: u64 = 1_000_000;
    for &loss in &[0.01, 0.05, 0.20] {
        for &burst in &[1.0, 3.0, 10.0] {
            let (measured, mean_burst) = measure_loss(lossy(loss, burst, 42), N);
            let expected_burst = if burst <= 1.0 { 1.0 / (1.0 - loss) } else { burst };
            println!(
                "loss {:>4.1}% burst {:>4.1}: measured loss {:.3}% (err {:+.3} pp), mean burst {:.3} (expected {:.3}, err {:+.1}%)",
                loss * 100.0,
                burst,
                measured * 100.0,
                (measured - loss) * 100.0,
                mean_burst,
                expected_burst,
                (mean_burst / expected_burst - 1.0) * 100.0
            );
            assert!((measured - loss).abs() <= 0.003, "loss {loss} burst {burst}: measured {measured}");
            assert!(
                (mean_burst - expected_burst).abs() <= 0.10 * expected_burst,
                "loss {loss} burst {burst}: mean burst {mean_burst}"
            );
        }
    }
}

/// Spread of the loss estimate across seeds for the burstiest case (informational + loose bound).
#[test]
fn random_loss_across_seeds() {
    let mut worst: f64 = 0.0;
    for seed in 1..=5u64 {
        let (measured, _) = measure_loss(lossy(0.20, 10.0, seed), 1_000_000);
        worst = worst.max((measured - 0.20).abs());
    }
    println!("loss 20% burst 10, seeds 1..=5: worst error {:.3} pp", worst * 100.0);
    assert!(worst <= 0.006, "worst {worst}");
}

#[test]
fn loss_edge_cases_do_not_panic() {
    let (all, _) = measure_loss(lossy(1.0, 1.0, 3), 10_000);
    assert_eq!(all, 1.0);
    let (all_bursty, _) = measure_loss(lossy(1.0, 5.0, 3), 10_000);
    assert_eq!(all_bursty, 1.0);
    let (none, _) = measure_loss(lossy(0.0, 5.0, 3), 10_000);
    assert_eq!(none, 0.0);
    let (nan, _) = measure_loss(lossy(f64::NAN, f64::NAN, 3), 10_000);
    assert_eq!(nan, 0.0);
    // P(Good->Bad) would exceed 1: clamped, achieved loss = burst / (burst + 1) = 0.6.
    let (clamped, _) = measure_loss(lossy(0.9, 1.5, 3), 200_000);
    assert!((clamped - 0.6).abs() < 0.01, "clamped {clamped}");
    // Zero-length and huge packets, time near u64::MAX.
    let mut m = LinkModel::new(LinkConfig { rate_bps: 1_000, ..LinkConfig::default() });
    let _ = m.offer(0, 0);
    let _ = m.offer(u64::MAX - 5, 65_535);
    let _ = m.offer(u64::MAX, usize::MAX);
}

#[test]
fn delay_without_bottleneck() {
    let mut m = LinkModel::new(LinkConfig { delay_us: 25_000, ..LinkConfig::default() });
    for t in [0u64, 7, 1_000, 123_456] {
        assert_eq!(m.offer(t, 1200), Fate::Deliver { at_us: t + 25_000 });
    }
    assert_eq!(m.stats().last_queue_delay_us, 0);
}

/// Saturated bottleneck delivers at exactly cfg.rate (within 1%; in practice far better), also
/// for rates whose per-packet serialization time is fractional.
#[test]
fn bottleneck_delivers_at_rate_when_saturated() {
    const LEN: usize = 1200;
    for &rate in &[1_000_000u64, 7_000_000, 20_000_000, 1_000_000_000] {
        let mut m = LinkModel::new(LinkConfig { rate_bps: rate, delay_us: 5_000, ..LinkConfig::default() });
        let tx_us = LEN as f64 * 8e6 / rate as f64;
        let n = 200_000u64;
        let (mut first, mut last, mut delivered) = (None, 0u64, 0u64);
        for i in 0..n {
            // Offer at twice the bottleneck rate.
            let t = (i as f64 * tx_us / 2.0) as u64;
            if let Fate::Deliver { at_us } = m.offer(t, LEN) {
                first.get_or_insert(at_us);
                last = at_us;
                delivered += 1;
            }
        }
        let first = first.expect("something delivered");
        let secs = (last - first) as f64 / 1e6;
        let measured = (delivered - 1) as f64 * LEN as f64 * 8.0 / secs;
        let err = measured / rate as f64 - 1.0;
        println!(
            "rate {:>10} bps: measured {:.1} bps (err {:+.5}%), delivered {}, queue drops {}",
            rate,
            measured,
            err * 100.0,
            delivered,
            m.stats().dropped_queue
        );
        assert!(m.stats().dropped_queue > 0, "should be saturated");
        assert!(err.abs() < 0.01, "rate {rate}: measured {measured}");
        // No drift: the last departure is where exact arithmetic puts it (+-2 us of flooring).
        let expected_span = (delivered - 1) as f64 * tx_us;
        assert!(((last - first) as f64 - expected_span).abs() <= 2.0, "drift at rate {rate}");
    }
}

#[test]
fn drop_tail_exact_capacity() {
    // 1 Mbit/s: 1200 B take 9600 us. Capacity 12000 B = 10 packets.
    let mut m = LinkModel::new(LinkConfig { rate_bps: 1_000_000, queue_bytes: 12_000, ..LinkConfig::default() });
    let fates: Vec<Fate> = (0..20).map(|_| m.offer(0, 1200)).collect();
    for (i, f) in fates.iter().enumerate() {
        if i < 10 {
            assert!(matches!(f, Fate::Deliver { .. }), "packet {i}: {f:?}");
        } else {
            assert_eq!(*f, Fate::Drop(DropReason::QueueFull), "packet {i}");
        }
    }
    assert_eq!(m.stats().dropped_queue, 10);
    // Once drained, packets are accepted again with no queueing delay.
    assert!(matches!(m.offer(96_000, 1200), Fate::Deliver { .. }));
    assert_eq!(m.stats().last_queue_delay_us, 0);
}

#[test]
fn auto_queue_capacity() {
    let c = LinkConfig { rate_bps: 20_000_000, delay_us: 25_000, ..LinkConfig::default() };
    assert_eq!(c.queue_capacity(), 250_000);
    let small = LinkConfig { rate_bps: 1_000_000, delay_us: 10_000, ..LinkConfig::default() };
    assert_eq!(small.queue_capacity(), 65_536);
    let explicit = LinkConfig { queue_bytes: 5_000, ..small.clone() };
    assert_eq!(explicit.queue_capacity(), 5_000);
    // Behaviour: 65 packets of 1000 B fit in 64 KiB, the 66th does not.
    let mut m = LinkModel::new(small);
    let accepted = (0..100).filter(|_| matches!(m.offer(0, 1000), Fate::Deliver { .. })).count();
    assert_eq!(accepted, 65);
}

#[test]
fn no_queue_drops_at_or_below_rate() {
    for &rate in &[1_000_000u64, 7_000_000, 50_000_000] {
        let tx_us = 1200.0 * 8e6 / rate as f64;
        let mut m = LinkModel::new(LinkConfig { rate_bps: rate, queue_bytes: 2_400, ..LinkConfig::default() });
        for i in 0..100_000u64 {
            // Exactly at the rate (rounded up so offers never come early).
            let t = (i as f64 * tx_us).ceil() as u64;
            m.offer(t, 1200);
        }
        assert_eq!(m.stats().dropped_queue, 0, "rate {rate}");
    }
}

/// Drop-tail decision matches the definition for an irregular arrival pattern: a drop only when
/// the queue (from its reported delay) plus the packet exceeds capacity, never otherwise.
#[test]
fn drop_tail_only_when_queue_exceeded() {
    let rate = 10_000_000u64;
    let cap = 30_000usize;
    let mut m = LinkModel::new(LinkConfig { rate_bps: rate, queue_bytes: cap, ..LinkConfig::default() });
    let mut rng = TestRng(0x1234_5678);
    let mut t = 0u64;
    let (mut drops, mut accepts) = (0, 0);
    for _ in 0..200_000 {
        // Bursts at ~60 Mbit/s separated by occasional idle gaps that let the queue drain.
        t += if rng.below(50) == 0 { rng.below(40_000) } else { rng.below(200) };
        let len = 64 + rng.below(1400) as usize;
        let fate = m.offer(t, len);
        let qd = m.stats().last_queue_delay_us as f64;
        let bytes_lo = qd * rate as f64 / 8e6; // reported delay is floored to whole us
        let bytes_hi = (qd + 1.0) * rate as f64 / 8e6;
        match fate {
            Fate::Drop(DropReason::QueueFull) => {
                drops += 1;
                assert!(bytes_hi + len as f64 > cap as f64, "spurious drop: queued~{bytes_lo} len {len}");
            }
            Fate::Deliver { .. } => {
                accepts += 1;
                assert!(bytes_lo + len as f64 <= cap as f64 + 1.0, "missed drop: queued~{bytes_lo} len {len}");
            }
            Fate::Drop(r) => panic!("unexpected {r:?}"),
        }
    }
    assert!(drops > 1_000 && accepts > 1_000, "pattern exercised both: {drops} drops, {accepts} accepts");
}

#[test]
fn arrivals_monotonic_without_reorder() {
    let base = LinkConfig { delay_us: 10_000, jitter_us: 50_000, seed: 9, ..LinkConfig::default() };
    let mut m = LinkModel::new(base.clone());
    let mut last = 0;
    for i in 0..100_000u64 {
        if let Fate::Deliver { at_us } = m.offer(i * 1_000, 1200) {
            assert!(at_us >= last, "arrival went backwards");
            assert!(at_us >= i * 1_000 + 10_000);
            last = at_us;
        }
    }
    // With reorder enabled the same jitter does reorder, and stays within [delay, delay+jitter].
    let mut m = LinkModel::new(LinkConfig { reorder: true, ..base });
    let (mut inversions, mut last, mut sum, mut lo, mut hi) = (0, 0u64, 0f64, u64::MAX, 0u64);
    let n = 100_000u64;
    for i in 0..n {
        if let Fate::Deliver { at_us } = m.offer(i * 1_000, 1200) {
            let extra = at_us - (i * 1_000 + 10_000);
            assert!(extra <= 50_000);
            sum += extra as f64;
            lo = lo.min(extra);
            hi = hi.max(extra);
            if at_us < last {
                inversions += 1;
            }
            last = at_us;
        }
    }
    let mean = sum / n as f64;
    assert!(inversions > 1_000, "inversions {inversions}");
    assert!((mean - 25_000.0).abs() < 500.0, "jitter mean {mean}");
    assert!(lo < 100 && hi > 49_900, "jitter range [{lo}, {hi}]");
}

fn run_script(seed: u64) -> Vec<Fate> {
    let mut m = LinkModel::new(LinkConfig {
        loss: 0.1,
        burst: 3.0,
        jitter_us: 5_000,
        rate_bps: 5_000_000,
        queue_bytes: 20_000,
        reorder: true,
        seed,
        ..LinkConfig::default()
    });
    m.outage(200_000, 400_000, 0.5);
    let mut rng = TestRng(77);
    let mut t = 0;
    (0..50_000)
        .map(|_| {
            t += rng.below(1_500); // ~8 Mbit/s offered into 5 Mbit/s
            m.offer(t, 100 + rng.below(1300) as usize)
        })
        .collect()
}

#[test]
fn same_seed_same_fates() {
    let a = run_script(5);
    let b = run_script(5);
    assert_eq!(a, b);
    let c = run_script(6);
    assert_ne!(a, c);
    assert!(a.iter().any(|f| matches!(f, Fate::Drop(DropReason::Random))));
    assert!(a.iter().any(|f| matches!(f, Fate::Drop(DropReason::Outage))));
    assert!(a.iter().any(|f| matches!(f, Fate::Drop(DropReason::QueueFull))));
}

#[test]
fn set_config_live_changes_loss() {
    let mut m = LinkModel::new(lossy(0.0, 1.0, 11));
    let drops_in = |m: &mut LinkModel, from: u64| {
        (from..from + 20_000).filter(|&i| matches!(m.offer(i * 100, 500), Fate::Drop(_))).count()
    };
    assert_eq!(drops_in(&mut m, 0), 0);
    m.set_config(lossy(0.5, 1.0, 11));
    assert_eq!(m.config().loss, 0.5);
    let d = drops_in(&mut m, 20_000);
    assert!((9_000..=11_000).contains(&d), "drops after set_config: {d}");
    m.set_config(lossy(0.0, 1.0, 11));
    assert_eq!(drops_in(&mut m, 40_000), 0);
}

#[test]
fn set_config_keeps_queue_and_rng() {
    // Queue continues: 5 x 1200 B at 1 Mbit/s queue 48 ms; then the rate doubles.
    let mut m = LinkModel::new(LinkConfig { rate_bps: 1_000_000, delay_us: 0, ..LinkConfig::default() });
    for _ in 0..5 {
        m.offer(0, 1200);
    }
    m.set_config(LinkConfig { rate_bps: 2_000_000, delay_us: 0, ..LinkConfig::default() });
    assert_eq!(m.offer(0, 1200), Fate::Deliver { at_us: 48_000 + 4_800 });
    assert_eq!(m.stats().last_queue_delay_us, 48_000);

    // RNG continues (not reseeded, even if the seed field changes).
    let cfg = LinkConfig { loss: 0.3, jitter_us: 1_000, reorder: true, seed: 7, ..LinkConfig::default() };
    let mut a = LinkModel::new(cfg.clone());
    let mut b = LinkModel::new(cfg.clone());
    let mut fa: Vec<Fate> = (0..1_000).map(|i| a.offer(i * 10, 100)).collect();
    a.set_config(LinkConfig { seed: 999, ..cfg });
    fa.extend((1_000..2_000).map(|i| a.offer(i * 10, 100)));
    let fb: Vec<Fate> = (0..2_000).map(|i| b.offer(i * 10, 100)).collect();
    assert_eq!(fa, fb);
}

#[test]
fn outage_applies_only_inside_interval() {
    let mut m = LinkModel::new(LinkConfig::default());
    m.outage(100_000, 200_000, 1.0);
    for i in 0..300u64 {
        let t = i * 1_000;
        let fate = m.offer(t, 1000);
        if (100_000..200_000).contains(&t) {
            assert_eq!(fate, Fate::Drop(DropReason::Outage), "t={t}");
        } else {
            assert!(matches!(fate, Fate::Deliver { .. }), "t={t}: {fate:?}");
        }
    }
    assert_eq!(m.stats().dropped_outage, 100);

    // Partial outage probability.
    let mut m = LinkModel::new(LinkConfig { seed: 4, ..LinkConfig::default() });
    m.outage(0, 100_000_000, 0.3);
    let drops = (0..100_000u64).filter(|i| matches!(m.offer(i * 100, 100), Fate::Drop(DropReason::Outage))).count();
    assert!((drops as f64 / 1e5 - 0.3).abs() < 0.01, "partial outage {drops}");

    // Overlapping outages combine: 1 - 0.5 * 0.5 = 75%.
    let mut m = LinkModel::new(LinkConfig { seed: 4, ..LinkConfig::default() });
    m.outage(0, 10_000_000, 0.5);
    m.outage(0, 10_000_000, 0.5);
    let drops = (0..100_000u64).filter(|i| matches!(m.offer(*i * 10, 100), Fate::Drop(_))).count();
    assert!((drops as f64 / 1e5 - 0.75).abs() < 0.01, "combined outage {drops}");
}

#[test]
fn outage_drop_consumes_bottleneck_time() {
    let mut m = LinkModel::new(LinkConfig { rate_bps: 1_000_000, ..LinkConfig::default() });
    m.outage(0, 1, 1.0);
    assert_eq!(m.offer(0, 1200), Fate::Drop(DropReason::Outage));
    let fate = m.offer(1, 1200);
    assert!(matches!(fate, Fate::Deliver { .. }));
    assert_eq!(m.stats().last_queue_delay_us, 9_599);
}

#[test]
fn stats_are_consistent() {
    let mut m = LinkModel::new(LinkConfig {
        loss: 0.05,
        burst: 2.0,
        rate_bps: 2_000_000,
        queue_bytes: 10_000,
        ..LinkConfig::default()
    });
    m.outage(1_000_000, 2_000_000, 0.2);
    let mut rng = TestRng(3);
    let (mut t, mut bytes, mut del_bytes) = (0u64, 0u64, 0u64);
    for _ in 0..100_000 {
        t += rng.below(4_000);
        let len = 1 + rng.below(1499) as usize;
        bytes += len as u64;
        if let Fate::Deliver { .. } = m.offer(t, len) {
            del_bytes += len as u64;
        }
    }
    let s = m.stats();
    assert_eq!(s.offered, 100_000);
    assert_eq!(s.offered, s.delivered + s.dropped_random + s.dropped_queue + s.dropped_outage);
    assert_eq!(s.bytes_offered, bytes);
    assert_eq!(s.bytes_delivered, del_bytes);
    assert!(s.dropped_random > 0 && s.dropped_queue > 0 && s.dropped_outage > 0);
}
