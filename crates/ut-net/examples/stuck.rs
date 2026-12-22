//! Regression check for the resend-sender deadlock: long runs at the demo's default link settings.
use ut_impair::LinkConfig;
use ut_net::sim::{run, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode};
fn main() {
    let mut worst = 0.0f64;
    for seed in 1..=20u64 {
        let fwd = LinkConfig { loss: 0.03, burst: 2.0, delay_us: 25_000, jitter_us: 3_000, rate_bps: 20_000_000, seed, ..Default::default() };
        let rev = LinkConfig { delay_us: 25_000, jitter_us: 3_000, seed: seed + 50, ..Default::default() };
        let r = run(&SimConfig { cfg: Config { mode: Mode::Arq, cc: CcKind::LossBased, ..Default::default() }, fwd, rev, workload: Workload::Bulk { bytes: 20_000_000 }, max_time_us: 600_000_000 });
        let secs = r.completion_us as f64 / 1e6;
        worst = worst.max(secs);
        println!("seed {seed:>2}: {} in {secs:>6.1} s ({:.1} Mbit/s)", if r.verified { "ok" } else { "STUCK/INCOMPLETE" }, r.goodput_bps / 1e6);
    }
    println!("slowest: {worst:.1} s");
}
