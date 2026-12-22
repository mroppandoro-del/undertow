//! Unit and property tests for the encoder/decoder (deterministic, no external crates).
//!
//! The property-test budget can be scaled with the environment variable `FL_PROP_SCALE`
//! (default 1; e.g. `FL_PROP_SCALE=10 cargo test --release -p ut-core`).

use super::*;
use std::collections::BinaryHeap;

/// Small deterministic test RNG (SplitMix64).
struct TRng(u64);
impl TRng {
    fn next(&mut self) -> u64 {
        rng::splitmix64(&mut self.0)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
    fn range(&mut self, lo: u64, hi_incl: u64) -> u64 {
        lo + self.below(hi_incl - lo + 1)
    }
    fn f64(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn chance(&mut self, p: f64) -> bool {
        self.f64() < p
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn scale() -> u64 {
    std::env::var("FL_PROP_SCALE").ok().and_then(|s| s.parse().ok()).unwrap_or(1).max(1)
}

/// Repair payload computed directly from the true data (independent of Encoder).
fn truth_repair(truth: &[Vec<u8>], start: u32, len: u16, seed: u32) -> Vec<u8> {
    let mut c = Vec::new();
    rng::repair_coeffs(seed, start, len, &mut c);
    let mut out = vec![0u8; truth[0].len()];
    for (k, &ck) in c.iter().enumerate() {
        gf256::mul_add_row(&mut out, &truth[start as usize + k], ck);
    }
    out
}

fn random_truth(r: &mut TRng, n: usize, ss: usize) -> Vec<Vec<u8>> {
    (0..n).map(|_| r.bytes(ss)).collect()
}

// ------------------------------------------------------------------ Encoder

#[test]
fn encoder_basics() {
    let mut e = Encoder::new(4);
    assert_eq!(e.symbol_size(), 4);
    assert_eq!((e.base(), e.end()), (0, 0));
    assert_eq!(e.push(&[1, 2]), 0);
    assert_eq!(e.push(&[3, 4, 5, 6]), 1);
    assert_eq!(e.push(&[]), 2);
    assert_eq!(e.source(0), Some(&[1, 2, 0, 0][..]));
    assert_eq!(e.source(2), Some(&[0, 0, 0, 0][..]));
    assert_eq!(e.source(3), None);
    let mut out = Vec::new();
    assert!(e.repair(0, 3, 77, &mut out));
    let truth: Vec<Vec<u8>> = (0..3).map(|i| e.source(i).unwrap().to_vec()).collect();
    assert_eq!(out, truth_repair(&truth, 0, 3, 77));
    assert!(!e.repair(0, 0, 1, &mut out), "empty repair");
    assert!(!e.repair(1, 3, 1, &mut out), "beyond end");
    e.release_upto(2);
    assert_eq!((e.base(), e.end()), (2, 3));
    assert_eq!(e.source(1), None);
    assert!(!e.repair(1, 2, 1, &mut out), "below base");
    assert!(e.repair(2, 1, 9, &mut out));
    e.release_upto(1); // never backwards
    assert_eq!(e.base(), 2);
    e.release_upto(100); // clamps at end
    assert_eq!((e.base(), e.end()), (3, 3));
    assert_eq!(e.push(&[9]), 3);
    assert_eq!(e.source(3), Some(&[9, 0, 0, 0][..]), "reused buffer is re-zeroed");
}

#[test]
fn single_symbol_repair_scales_source() {
    let mut e = Encoder::new(3);
    e.push(&[1, 2, 3]);
    let mut out = Vec::new();
    assert!(e.repair(0, 1, 5, &mut out));
    let mut c = Vec::new();
    rng::repair_coeffs(5, 0, 1, &mut c);
    assert_eq!(out, vec![gf256::mul(c[0], 1), gf256::mul(c[0], 2), gf256::mul(c[0], 3)]);
}

// ------------------------------------------------------------------ Decoder unit tests

#[test]
fn decoder_clean_stream_no_matrix_work() {
    let mut r = TRng(1);
    let truth = random_truth(&mut r, 50, 16);
    let mut d = Decoder::new(16, 64);
    for (i, s) in truth.iter().enumerate() {
        assert!(d.add_source(i as u32, s));
        assert_eq!(d.pending_rows(), 0);
        assert_eq!(d.dof_missing(), 0);
        let (idx, data) = d.pop_decoded().unwrap();
        assert_eq!(idx, i as u32);
        assert_eq!(&data, s);
    }
    assert!(d.pop_decoded().is_none());
    assert_eq!(d.decoded_upto(), 50);
    assert!(!d.add_source(3, &truth[3]), "already popped");
    d.check_invariants(Some(&truth));
}

#[test]
fn decoder_rejects_malformed() {
    let mut d = Decoder::new(8, 16);
    let z = [0u8; 8];
    assert!(!d.add_repair(0, 0, 1, &z), "len 0");
    assert!(!d.add_repair(0, 2, 1, &[0u8; 7]), "short data");
    assert!(!d.add_repair(0, 2, 1, &[0u8; 9]), "long data");
    assert!(!d.add_source(0, &[0u8; 7]), "short source");
    assert!(!d.add_repair(0, 17, 1, &z), "beyond window");
    assert!(!d.add_repair(10, 7, 1, &z), "beyond window (end 17)");
    assert!(!d.add_source(16, &z), "source beyond window");
    assert!(!d.add_repair(u32::MAX - 3, 100, 1, &z), "overflowing range");
    assert!(!d.add_source(u32::MAX, &z));
    assert_eq!(d.known_end(), 0, "rejected packets do not extend known_end");
    assert!(d.add_repair(0, 16, 1, &z), "exactly the window is fine");
    assert_eq!(d.known_end(), 16);
    assert_eq!(d.dof_missing(), 15);
    d.check_invariants(None);
    // Huge max_window does not overflow.
    let mut d = Decoder::new(1, u32::MAX);
    assert!(!d.add_source(u32::MAX, &[1]));
    assert!(d.add_source(5, &[1]));
}

#[test]
fn decoder_duplicates_and_non_innovative() {
    let mut r = TRng(2);
    let truth = random_truth(&mut r, 4, 5);
    let mut d = Decoder::new(5, 16);
    let rep = truth_repair(&truth, 0, 4, 9);
    assert!(d.add_repair(0, 4, 9, &rep));
    assert!(!d.add_repair(0, 4, 9, &rep), "exact duplicate");
    assert_eq!(d.dof_missing(), 3);
    assert_eq!(d.pending_rows(), 1);
    assert!(d.add_source(1, &truth[1]));
    assert!(!d.add_source(1, &truth[1]), "duplicate source");
    let rep2 = truth_repair(&truth, 0, 4, 10);
    assert!(d.add_repair(0, 4, 10, &rep2));
    d.check_invariants(Some(&truth));
    assert_eq!(d.dof_missing(), 1);
    assert!(d.add_source(3, &truth[3]));
    // Now everything is solved.
    assert_eq!(d.solved_upto(), 4);
    assert_eq!(d.dof_missing(), 0);
    assert_eq!(d.pending_rows(), 0);
    assert!(!d.add_repair(0, 4, 11, &truth_repair(&truth, 0, 4, 11)), "all known");
    for i in 0..4 {
        assert_eq!(d.pop_decoded().unwrap(), (i, truth[i as usize].clone()));
    }
    d.check_invariants(Some(&truth));
}

#[test]
fn decoder_pure_repairs_solve_window() {
    let mut r = TRng(3);
    for n in [1usize, 2, 10, 64] {
        let truth = random_truth(&mut r, n, 33);
        let mut d = Decoder::new(33, 64);
        let mut innovative = 0;
        let mut seed = 0;
        while d.solved_upto() < n as u32 {
            seed += 1;
            assert!(seed < 10 * n as u32 + 20);
            let rep = truth_repair(&truth, 0, n as u16, seed);
            if d.add_repair(0, n as u16, seed, &rep) {
                innovative += 1;
            }
            d.check_invariants(Some(&truth));
        }
        assert_eq!(innovative, n);
        for i in 0..n {
            assert_eq!(d.pop_decoded().unwrap(), (i as u32, truth[i].clone()));
        }
    }
}

#[test]
fn decoder_repair_overlapping_popped_symbols() {
    let mut r = TRng(4);
    let truth = random_truth(&mut r, 20, 9);
    let mut d = Decoder::new(9, 16);
    for i in 0..10 {
        assert!(d.add_source(i, &truth[i as usize]));
        d.pop_decoded().unwrap();
    }
    // Lost 10; a repair over [4, 12) arrives, overlapping popped 4..10.
    assert!(d.add_source(11, &truth[11]));
    assert!(d.add_repair(4, 8, 3, &truth_repair(&truth, 4, 8, 3)));
    assert_eq!(d.pop_decoded().unwrap(), (10, truth[10].clone()));
    assert_eq!(d.pop_decoded().unwrap(), (11, truth[11].clone()));
    d.check_invariants(Some(&truth));
    // History is bounded by max_window: starting below it is rejected.
    assert_eq!(d.history_start(), 0);
    d.set_history_limit(4);
    assert_eq!(d.history_start(), 8);
    assert_eq!(d.held_symbols().1, 4);
    assert!(!d.add_repair(7, 6, 1, &truth_repair(&truth, 7, 6, 1)));
    assert!(d.add_repair(8, 6, 1, &truth_repair(&truth, 8, 6, 1)));
    assert_eq!(d.dof_missing(), 1);
    d.check_invariants(Some(&truth));
}

#[test]
fn decoder_source_on_pivot_column_reinserts_row() {
    let mut r = TRng(5);
    let truth = random_truth(&mut r, 6, 4);
    let mut d = Decoder::new(4, 16);
    assert!(d.add_repair(0, 6, 1, &truth_repair(&truth, 0, 6, 1)));
    assert!(d.add_repair(0, 6, 2, &truth_repair(&truth, 0, 6, 2)));
    d.check_invariants(Some(&truth));
    // Pivots are 0 and 1; supply them as sources so rows must move their pivots.
    assert!(d.add_source(0, &truth[0]));
    d.check_invariants(Some(&truth));
    assert!(d.add_source(1, &truth[1]));
    d.check_invariants(Some(&truth));
    assert_eq!(d.pending_rows(), 2);
    assert!(d.add_source(4, &truth[4]));
    assert!(d.add_source(5, &truth[5]));
    d.check_invariants(Some(&truth));
    assert_eq!(d.solved_upto(), 6);
    assert_eq!(d.pending_rows(), 0);
}

// ------------------------------------------------------------------ Property tests

/// Loss process for the simulated channel.
#[derive(Clone, Copy, Debug)]
enum Loss {
    Iid(f64),
    /// Gilbert channel: long-run loss `p`, mean burst length `burst`.
    Gilbert { p: f64, burst: f64, bad: bool },
}

impl Loss {
    fn lost(&mut self, r: &mut TRng) -> bool {
        match self {
            Loss::Iid(p) => r.chance(*p),
            Loss::Gilbert { p, burst, bad } => {
                if *bad {
                    if r.chance(1.0 / *burst) {
                        *bad = false;
                    }
                } else if r.chance(*p / (*burst * (1.0 - *p))) {
                    *bad = true;
                }
                *bad
            }
        }
    }
}

#[derive(Clone, Debug)]
enum Pkt {
    Source(u32, Vec<u8>),
    Repair(u32, u16, u32, Vec<u8>),
}

/// In-flight packet ordered by (arrival step, sequence) for a min-heap.
struct Flight {
    at: u64,
    seq: u64,
    pkt: Pkt,
}
impl PartialEq for Flight {
    fn eq(&self, o: &Self) -> bool {
        (self.at, self.seq) == (o.at, o.seq)
    }
}
impl Eq for Flight {}
impl PartialOrd for Flight {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Flight {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (o.at, o.seq).cmp(&(self.at, self.seq)) // reversed: min-heap
    }
}

#[derive(Clone, Debug)]
struct Trial {
    seed: u64,
    n: usize,
    ss: usize,
    cap: u32,
    loss: Loss,
    /// Probability that a sent packet is duplicated.
    dup: f64,
    /// Max extra random delay (steps) -> reordering.
    jitter: u64,
    /// One-way delay in steps (both directions).
    delay: u64,
    /// Proactive repair probability after each source packet.
    repair_p: f64,
    /// Probability of an extra "wild" repair over an arbitrary range built from the truth.
    wild_p: f64,
    /// Check full invariants (incl. equation consistency) every this many packets.
    check_every: u64,
}

#[derive(Debug, Default)]
struct TrialStats {
    steps: u64,
    sent: u64,
    innovative: u64,
    rejected_wild: u64,
    max_slots: usize,
    max_rows: usize,
}

/// Simulate a sliding-window sender, a lossy/reordering/duplicating channel with delayed
/// feedback, and the decoder; verify bit-exact in-order delivery.
fn run_trial(t: &Trial) -> TrialStats {
    let mut r = TRng(t.seed);
    let truth = random_truth(&mut r, t.n, t.ss);
    let mut enc = Encoder::new(t.ss);
    let mut dec = Decoder::new(t.ss, t.cap);
    let mut loss = t.loss;
    let mut net: BinaryHeap<Flight> = BinaryHeap::new();
    let mut fb: VecDeque<(u64, u32)> = VecDeque::new(); // (arrival step, decoded_upto)
    let mut acked = 0u32;
    let mut seq = 0u64;
    let mut seed_ctr = (t.seed as u32).wrapping_mul(2654435761);
    let mut st = TrialStats::default();
    let mut next_expected = 0u32;
    let mut packets_in = 0u64;
    let max_steps = 200 * t.n as u64 + 20_000;
    let mut buf = Vec::new();

    let mut send = |pkt: Pkt, step: u64, r: &mut TRng, loss: &mut Loss, net: &mut BinaryHeap<Flight>, st: &mut TrialStats| {
        st.sent += 1;
        if loss.lost(r) {
            return;
        }
        let copies = if r.chance(t.dup) { 2 } else { 1 };
        for _ in 0..copies {
            let at = step + t.delay + r.range(0, t.jitter);
            seq += 1;
            net.push(Flight { at, seq, pkt: pkt.clone() });
        }
    };

    for step in 0..max_steps {
        st.steps = step;
        // Feedback arrives at the sender.
        while fb.front().is_some_and(|f| f.0 <= step) {
            acked = acked.max(fb.pop_front().unwrap().1);
        }
        enc.release_upto(acked);

        // Sender: one packet per step (plus an optional proactive repair).
        let done_pushing = enc.end() as usize == t.n;
        if !done_pushing && enc.end().saturating_sub(acked) < t.cap {
            let idx = enc.push(&truth[enc.end() as usize]);
            let data = enc.source(idx).unwrap().to_vec();
            send(Pkt::Source(idx, data), step, &mut r, &mut loss, &mut net, &mut st);
            if r.chance(t.repair_p) {
                let (s, l) = (enc.base(), (enc.end() - enc.base()) as u16);
                seed_ctr = seed_ctr.wrapping_add(1);
                assert!(enc.repair(s, l, seed_ctr, &mut buf));
                send(Pkt::Repair(s, l, seed_ctr, buf.clone()), step, &mut r, &mut loss, &mut net, &mut st);
            }
        } else if enc.end() > acked {
            // Window-limited or tail: repair over [acked, end).
            let (s, l) = (enc.base(), (enc.end() - enc.base()) as u16);
            seed_ctr = seed_ctr.wrapping_add(1);
            assert!(enc.repair(s, l, seed_ctr, &mut buf));
            send(Pkt::Repair(s, l, seed_ctr, buf.clone()), step, &mut r, &mut loss, &mut net, &mut st);
        }
        // Wild repair over an arbitrary range near the receiver window (some must be rejected).
        if r.chance(t.wild_p) {
            let lo = dec.decoded_upto().saturating_sub(t.cap + 8);
            let s = r.range(lo as u64, (dec.decoded_upto() as u64 + 8).min(t.n as u64 - 1)) as u32;
            let max_l = (t.n as u32 - s).min(t.cap + 8);
            let l = r.range(1, max_l as u64) as u16;
            seed_ctr = seed_ctr.wrapping_add(1);
            let data = truth_repair(&truth, s, l, seed_ctr);
            let would_reject = (s as u64 + l as u64) > dec.decoded_upto() as u64 + t.cap as u64
                || s < dec.history_start();
            let before = (dec.known_end(), dec.dof_missing(), dec.pending_rows());
            let ok = dec.add_repair(s, l, seed_ctr, &data);
            if would_reject {
                assert!(!ok);
                assert_eq!(before, (dec.known_end(), dec.dof_missing(), dec.pending_rows()));
                st.rejected_wild += 1;
            } else if ok {
                st.innovative += 1;
            }
        }

        // Receiver.
        while net.peek().is_some_and(|f| f.at <= step) {
            let f = net.pop().unwrap();
            let ok = match &f.pkt {
                Pkt::Source(i, d) => dec.add_source(*i, d),
                Pkt::Repair(s, l, sd, d) => dec.add_repair(*s, *l, *sd, d),
            };
            if ok {
                st.innovative += 1;
            }
            packets_in += 1;
            st.max_slots = st.max_slots.max(dec.held_symbols().0);
            st.max_rows = st.max_rows.max(dec.pending_rows());
            assert_eq!(dec.dof_missing() + dec.pending_rows() as u32, dec.unsolved());
            if packets_in % t.check_every == 0 {
                dec.check_invariants(Some(&truth));
            }
            while let Some((idx, data)) = dec.pop_decoded() {
                assert_eq!(idx, next_expected, "out of order delivery: {t:?}");
                assert!(data == truth[idx as usize], "corrupt symbol {idx}: {t:?}");
                next_expected += 1;
            }
        }
        fb.push_back((step + t.delay, dec.decoded_upto()));

        if dec.decoded_upto() as usize == t.n {
            break;
        }
    }
    assert_eq!(dec.decoded_upto() as usize, t.n, "did not finish in {max_steps} steps: {t:?}");
    dec.check_invariants(Some(&truth));
    assert_eq!(st.innovative, t.n as u64, "innovative count != rank: {t:?}");
    assert_eq!(dec.pending_rows(), 0);
    assert_eq!(dec.dof_missing(), 0);
    let (slots, hist) = dec.held_symbols();
    assert_eq!(slots, 0, "window memory not released");
    assert!(hist <= t.cap.min(65535) as usize);
    st
}

fn random_trial(r: &mut TRng, sizes: &[usize], max_n: usize) -> Trial {
    let ss = sizes[r.below(sizes.len() as u64) as usize];
    let n = r.range(1, max_n as u64) as usize;
    let cap = [16u32, 32, 64, 128, 256, 512, 1024][r.below(7) as usize];
    let loss = if r.chance(0.5) {
        Loss::Iid(r.f64() * 0.5)
    } else {
        Loss::Gilbert { p: 0.02 + r.f64() * 0.48, burst: r.range(2, 50) as f64, bad: false }
    };
    Trial {
        seed: r.next(),
        n,
        ss,
        cap,
        loss,
        dup: if r.chance(0.5) { r.f64() * 0.2 } else { 0.0 },
        jitter: if r.chance(0.5) { r.range(0, 20) } else { 0 },
        delay: r.range(1, 40),
        repair_p: r.f64() * 0.5,
        wild_p: if r.chance(0.3) { 0.05 } else { 0.0 },
        check_every: r.range(1, 50),
    }
}

#[test]
fn property_small_symbols_random_trials() {
    let mut r = TRng(0xC0FFEE);
    let trials = 60 * scale();
    let mut total = TrialStats::default();
    for _ in 0..trials {
        let t = random_trial(&mut r, &[1, 7], 3000);
        let st = run_trial(&t);
        total.sent += st.sent;
        total.rejected_wild += st.rejected_wild;
        total.max_rows = total.max_rows.max(st.max_rows);
        total.max_slots = total.max_slots.max(st.max_slots);
    }
    println!("small-symbol trials: {trials}, packets sent {}, wild rejected {}, max rows {}, max slots {}",
        total.sent, total.rejected_wild, total.max_rows, total.max_slots);
    assert!(total.rejected_wild > 0, "wild rejection path not exercised");
}

#[test]
fn property_large_symbols_random_trials() {
    let mut r = TRng(0xBADC0DE);
    let trials = 12 * scale();
    for _ in 0..trials {
        let mut t = random_trial(&mut r, &[1200], 600);
        t.check_every = t.check_every.max(20);
        run_trial(&t);
    }
}

#[test]
fn property_extreme_cases() {
    let base = Trial {
        seed: 1,
        n: 3000,
        ss: 7,
        cap: 1024,
        loss: Loss::Iid(0.5),
        dup: 0.1,
        jitter: 30,
        delay: 25,
        repair_p: 0.3,
        wild_p: 0.02,
        check_every: 97,
    };
    let cases = vec![
        base.clone(),
        Trial { loss: Loss::Gilbert { p: 0.5, burst: 50.0, bad: false }, seed: 2, ..base.clone() },
        Trial { cap: 16, seed: 3, ..base.clone() },
        Trial { cap: 16, loss: Loss::Gilbert { p: 0.5, burst: 50.0, bad: false }, seed: 4, ..base.clone() },
        Trial { n: 1, seed: 5, ..base.clone() },
        Trial { n: 2, ss: 1, cap: 16, seed: 6, ..base.clone() },
        Trial { loss: Loss::Iid(0.0), dup: 0.0, jitter: 0, repair_p: 0.0, wild_p: 0.0, seed: 7, check_every: 1000, ..base.clone() },
        Trial { ss: 1200, n: 400, cap: 256, seed: 8, check_every: 50, ..base.clone() },
    ];
    for t in &cases {
        let st = run_trial(t);
        println!("extreme case seed {}: steps {}, sent {}, max rows {}", t.seed, st.steps, st.sent, st.max_rows);
    }
}

/// A clean in-order stream never creates a pending row (sources take the fast path).
#[test]
fn clean_stream_has_no_rows() {
    let t = Trial {
        seed: 11,
        n: 2000,
        ss: 7,
        cap: 64,
        loss: Loss::Iid(0.0),
        dup: 0.0,
        jitter: 0,
        delay: 3,
        repair_p: 0.0,
        wild_p: 0.0,
        check_every: 100,
    };
    let st = run_trial(&t);
    assert_eq!(st.max_rows, 0);
}

/// Memory shrinks: after a burst of losses is repaired and popped, the window is empty and
/// history stays bounded by the configured limit.
#[test]
fn memory_is_released() {
    let mut r = TRng(12);
    let n = 5000usize;
    let truth = random_truth(&mut r, n, 32);
    let mut d = Decoder::new(32, 128);
    let mut peak = 0;
    for chunk in 0..(n / 100) {
        let lo = chunk * 100;
        // Lose 10 of every 100 sources, then send 12 repairs over the chunk.
        for i in lo..lo + 100 {
            if i % 10 != 3 {
                d.add_source(i as u32, &truth[i]);
            }
        }
        peak = peak.max(d.held_symbols().0);
        for s in 0..12u32 {
            let seed = (chunk as u32) * 100 + s;
            d.add_repair(lo as u32, 100, seed, &truth_repair(&truth, lo as u32, 100, seed));
        }
        while let Some((idx, data)) = d.pop_decoded() {
            assert_eq!(data, truth[idx as usize]);
        }
        assert_eq!(d.decoded_upto() as usize, lo + 100, "chunk {chunk} not decoded");
        let (slots, hist) = d.held_symbols();
        assert_eq!(slots, 0);
        assert!(hist <= 128);
    }
    assert!(peak >= 90);
    d.set_history_limit(0);
    assert_eq!(d.held_symbols(), (0, 0));
}
