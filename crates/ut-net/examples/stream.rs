//! 60 Hz message stream: latency and deadline misses, Fountain vs ARQ.
use ut_impair::LinkConfig;
use ut_net::sim::{run, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode};

fn pct(v: &mut Vec<u64>, p: f64) -> f64 { if v.is_empty() { return 0.0; } v.sort(); v[((v.len()-1) as f64 * p) as usize] as f64 / 1000.0 }

fn main() {
    for &(loss, burst, delay) in &[(0.0, 1.0, 40u64), (0.02, 1.0, 40), (0.05, 3.0, 40), (0.10, 2.0, 40), (0.05, 3.0, 100)] {
        print!("loss {:>4.1}% burst {:>3} owd {:>3}ms |", loss*100.0, burst, delay);
        for &(mode, cc, name) in &[(Mode::Fountain, CcKind::Model, "fountain"), (Mode::Arq, CcKind::Model, "arq+model"), (Mode::Arq, CcKind::LossBased, "arq+reno")] {
            let link = LinkConfig { loss, burst, delay_us: delay*1000, rate_bps: 20_000_000, seed: 11, ..Default::default() };
            let rev = LinkConfig { delay_us: delay*1000, seed: 12, ..Default::default() };
            let cfg = Config { mode, cc, symbol_size: 1000, deadline_us: Some(150_000), ..Default::default() };
            let mut r = run(&SimConfig { cfg, fwd: link, rev, workload: Workload::Messages { hz: 60, size: 1000, count: 600 }, max_time_us: 60_000_000 });
            let miss = r.deadline_misses as f64 * 100.0 / 600.0;
            print!(" {name}: p50 {:>5.0} p99 {:>5.0}ms miss {:>4.1}% ovh {:>5.1}%{} |", pct(&mut r.msg_latency_us, 0.5), pct(&mut r.msg_latency_us, 0.99), miss, r.overhead*100.0, if r.verified {""} else {" BAD"});
        }
        println!();
    }
}
