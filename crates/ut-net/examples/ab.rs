//! Quick A/B: Fountain+Model vs Arq+Model vs Arq+LossBased over the simulated link.
use ut_impair::LinkConfig;
use ut_net::sim::{run, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mb: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    for &(loss, burst, delay) in &[(0.0, 1.0, 25u64), (0.02, 1.0, 25), (0.05, 1.0, 25), (0.05, 4.0, 25), (0.10, 1.0, 50)] {
        print!("loss {:>4.1}% burst {:>3} owd {:>3}ms |", loss * 100.0, burst, delay);
        for &(mode, cc, name) in &[(Mode::Fountain, CcKind::Model, "fountain"), (Mode::Arq, CcKind::Model, "arq+model"), (Mode::Arq, CcKind::LossBased, "arq+reno")] {
            let link = LinkConfig { loss, burst, delay_us: delay * 1000, rate_bps: 20_000_000, seed: 7, ..Default::default() };
            let rev = LinkConfig { delay_us: delay * 1000, seed: 8, ..Default::default() };
            let t = std::time::Instant::now();
            let r = run(&SimConfig { cfg: Config { mode, cc, ..Default::default() }, fwd: link, rev, workload: Workload::Bulk { bytes: mb * 1_000_000 }, max_time_us: 120_000_000 });
            print!(" {name}: {:>5.1} Mbit/s ovh {:>4.1}% {}{} ({}ms) |", r.goodput_bps / 1e6, r.overhead * 100.0, if r.completed { "ok" } else { "INCOMPLETE" }, if r.verified { "" } else { " UNVERIFIED" }, t.elapsed().as_millis());
        }
        println!();
    }
}
