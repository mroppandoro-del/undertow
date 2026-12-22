//! Video freezes: a player with a playback buffer, fed by Fountain vs resend-based transports.
//! A piece arriving after its play time freezes the picture until it shows up (a "rebuffer").
//! Prints freezes per 20 s of video and total frozen time.
use ut_impair::LinkConfig;
use ut_net::sim::{run, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode};

/// Replays arrivals through a player that starts after `buffer_us`. When a piece is late the
/// picture freezes; like real players it resumes only once `refill_us` of video is in hand.
fn freezes(lat: &[u64], hz: u32, count: u32, buffer_us: u64, end_us: u64) -> (u32, f64) {
    let per = 1_000_000 / hz as u64;
    let arrive: Vec<u64> = (0..count as usize).map(|i| lat.get(i).map(|l| i as u64 * per + l).unwrap_or(end_us)).collect();
    let refill = (buffer_us / 2).max(per) / per; // pieces to have in hand before resuming
    let (mut n, mut frozen, mut shift, mut i) = (0u32, 0u64, 0u64, 0usize);
    while i < arrive.len() {
        let play = i as u64 * per + buffer_us + shift;
        if arrive[i] > play {
            // Frozen: wait until pieces i..i+refill have all arrived (or the clip ends).
            let upto = (i + refill as usize).min(arrive.len());
            let ready = arrive[i..upto].iter().copied().max().unwrap().min(end_us);
            let resume = ready.max(play);
            n += 1; frozen += resume - play; shift += resume - play;
        }
        i += 1;
    }
    (n, frozen as f64 / 1e6)
}

fn main() {
    let (hz, size, secs) = (500u32, 1000usize, 20u32); // 4 Mbit/s video
    let count = hz * secs;
    println!("4 Mbit/s video for {secs}s over a 20 Mbit/s link. freezes / seconds frozen (lower is better)\n");
    for &(loss, burst, owd, buf_ms, label) in &[
        (0.01, 1.0, 20u64, 2000u64, "1% loss, 2 s buffer (Netflix-ish)"),
        (0.03, 2.0, 20, 2000, "3% bursty, 2 s buffer"),
        (0.05, 2.0, 40, 2000, "5% bursty, 2 s buffer, far server"),
        (0.02, 1.0, 20, 300, "2% loss, 0.3 s buffer (live / call)"),
        (0.05, 2.0, 20, 300, "5% bursty, 0.3 s buffer (live / call)"),
        (0.02, 1.0, 40, 150, "2% loss, 150 ms (cloud gaming)"),
        (0.05, 2.0, 40, 150, "5% bursty, 150 ms (cloud gaming)"),
        (0.10, 2.0, 40, 150, "10% bursty, 150 ms (bad wifi)"),
    ] {
        print!("{label:<40}|");
        for &(mode, cc, name) in &[(Mode::Arq, CcKind::LossBased, "normal (TCP-style)"), (Mode::Arq, CcKind::Model, "smart resend"), (Mode::Fountain, CcKind::Model, "fountain")] {
            let link = LinkConfig { loss, burst, delay_us: owd * 1000, rate_bps: 20_000_000, seed: 21, ..Default::default() };
            let rev = LinkConfig { delay_us: owd * 1000, seed: 22, ..Default::default() };
            let cfg = Config { mode, cc, symbol_size: size, deadline_us: Some(buf_ms * 1000), ..Default::default() };
            let max = (secs as u64 + 40) * 1_000_000;
            let r = run(&SimConfig { cfg, fwd: link, rev, workload: Workload::Messages { hz, size, count }, max_time_us: max });
            let (n, s) = freezes(&r.msg_latency_us, hz, count, buf_ms * 1000, max);
            print!(" {name}: {n:>4} / {s:>5.1}s |");
        }
        println!();
    }
}
