//! ut-core micro-benchmarks. Run with:
//!
//! ```text
//! cargo run --offline --release -p ut-core --example bench
//! ```
//!
//! Reports `mul_add_row` throughput and decoder throughput (Mbit/s of source data recovered) at
//! 5% iid loss for windows 64, 256 and 1024, with 1200-byte symbols.
//!
//! Decoder methodology: a sliding-window sender (one packet per step, feedback delayed by
//! `W/4` steps (and a worst case with `W` steps), proactive repair every 10th source, repairs over `[acked, end)`, window-limited
//! or tail steps send repairs) is simulated once together with a decoder to record exactly the
//! packets that survive the 5% loss. A fresh decoder is then timed on that recorded packet list
//! (add + pop only; generating packets is not timed).

use std::hint::black_box;
use std::time::Instant;

use ut_core::coding::{Decoder, Encoder};
use ut_core::gf256;
use ut_core::rng::splitmix64;

fn bench_mul_add(len: usize, total_bytes: usize) -> f64 {
    let src: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
    let mut dst = vec![0u8; len];
    let iters = total_bytes / len;
    let t = Instant::now();
    for i in 0..iters {
        let c = 2 + (i % 253) as u8; // never 0 or 1: always the table path
        gf256::mul_add_row(black_box(&mut dst), black_box(&src), c);
    }
    black_box(&dst);
    (iters * len) as f64 / t.elapsed().as_secs_f64() / 1e6
}

fn bench_xor(len: usize, total_bytes: usize) -> f64 {
    let src: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
    let mut dst = vec![0u8; len];
    let iters = total_bytes / len;
    let t = Instant::now();
    for _ in 0..iters {
        gf256::mul_add_row(black_box(&mut dst), black_box(&src), 1);
    }
    black_box(&dst);
    (iters * len) as f64 / t.elapsed().as_secs_f64() / 1e6
}

enum Pkt {
    Source(u32, Vec<u8>),
    Repair(u32, u16, u32, Vec<u8>),
}

struct Recorded {
    packets: Vec<Pkt>,
    sent: u64,
    repairs_sent: u64,
    repair_span_sum: u64,
    enc_secs: f64,
}

/// Simulate sender + 5% loss + decoder once and record the delivered packets.
fn record(n: usize, ss: usize, window: u32, lag: usize, loss: f64, seed: u64) -> Recorded {
    let mut rs = seed;
    let truth: Vec<Vec<u8>> =
        (0..n).map(|_| (0..ss).map(|_| splitmix64(&mut rs) as u8).collect()).collect();
    let mut enc = Encoder::new(ss);
    let mut dec = Decoder::new(ss, window);
    let mut fb: std::collections::VecDeque<u32> = std::collections::VecDeque::new();
    let mut acked = 0u32;
    let mut rec = Recorded { packets: Vec::new(), sent: 0, repairs_sent: 0, repair_span_sum: 0, enc_secs: 0.0 };
    let mut seed_ctr = 1u32;
    let mut since_repair = 0;
    let mut buf = Vec::new();
    let max_steps = 50 * n as u64;
    for _ in 0..max_steps {
        if fb.len() >= lag {
            acked = acked.max(fb.pop_front().unwrap_or(0));
        }
        enc.release_upto(acked);
        let mut out: Vec<Pkt> = Vec::new();
        let t = Instant::now();
        let can_push = (enc.end() as usize) < n && enc.end() - acked < window;
        if can_push {
            let idx = enc.push(&truth[enc.end() as usize]);
            out.push(Pkt::Source(idx, enc.source(idx).unwrap_or(&[]).to_vec()));
            since_repair += 1;
        }
        if (!can_push && enc.end() > acked) || since_repair >= 10 {
            since_repair = 0;
            let (s, l) = (enc.base(), (enc.end() - enc.base()) as u16);
            seed_ctr += 1;
            if enc.repair(s, l, seed_ctr, &mut buf) {
                out.push(Pkt::Repair(s, l, seed_ctr, buf.clone()));
                rec.repairs_sent += 1;
                rec.repair_span_sum += l as u64;
            }
        }
        rec.enc_secs += t.elapsed().as_secs_f64();
        for p in out {
            rec.sent += 1;
            let lost = (splitmix64(&mut rs) >> 11) as f64 / (1u64 << 53) as f64 <= loss;
            if lost {
                continue;
            }
            match &p {
                Pkt::Source(i, d) => dec.add_source(*i, d),
                Pkt::Repair(s, l, sd, d) => dec.add_repair(*s, *l, *sd, d),
            };
            while dec.pop_decoded().is_some() {}
            rec.packets.push(p);
        }
        fb.push_back(dec.decoded_upto());
        if dec.decoded_upto() as usize == n {
            break;
        }
    }
    assert_eq!(dec.decoded_upto() as usize, n, "recording run did not finish");
    rec
}

fn bench_decoder(n: usize, ss: usize, window: u32, lag: usize) {
    let rec = record(n, ss, window, lag.max(1), 0.05, 0xDEC0DE ^ window as u64);
    let mut best = f64::INFINITY;
    let mut max_rows = 0;
    for _ in 0..3 {
        let mut dec = Decoder::new(ss, window);
        let mut popped = 0usize;
        let t = Instant::now();
        for p in &rec.packets {
            match p {
                Pkt::Source(i, d) => dec.add_source(*i, d),
                Pkt::Repair(s, l, sd, d) => dec.add_repair(*s, *l, *sd, d),
            };
            max_rows = max_rows.max(dec.pending_rows());
            while let Some(x) = dec.pop_decoded() {
                black_box(&x);
                popped += 1;
            }
        }
        let secs = t.elapsed().as_secs_f64();
        assert_eq!(popped, n);
        best = best.min(secs);
    }
    let mbit = (n * ss * 8) as f64 / best / 1e6;
    let enc_mbit = (n * ss * 8) as f64 / rec.enc_secs / 1e6;
    println!(
        "decoder W={window:5} fb-lag {lag:4}: {mbit:8.0} Mbit/s recovered | {n} symbols x {ss} B, {} delivered of {} sent, \
         repairs {} (avg span {:.0}), max pending rows {max_rows} | encoder ~{enc_mbit:.0} Mbit/s",
        rec.packets.len(),
        rec.sent,
        rec.repairs_sent,
        rec.repair_span_sum as f64 / rec.repairs_sent.max(1) as f64,
    );
}

fn main() {
    let gib = 1usize << 30;
    for len in [1200usize, 65536] {
        let a = bench_mul_add(len, gib);
        let b = bench_xor(len, gib);
        println!("mul_add_row len {len:6}: {a:8.0} MB/s (table path) | c=1 xor path {b:8.0} MB/s");
    }
    for w in [64u32, 256, 1024] {
        bench_decoder(20_000, 1200, w, w as usize / 4);
    }
    println!("worst case: feedback lag = W steps, so repairs span almost the whole window");
    for w in [64u32, 256, 1024] {
        bench_decoder(20_000, 1200, w, w as usize);
    }
}
