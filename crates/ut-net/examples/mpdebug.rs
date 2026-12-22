use ut_impair::LinkConfig;
use ut_net::multipath::{run_multipath, PathSpec};
use ut_net::{CcKind, Config, Mode};
fn p(loss: f64, d: u64, r: u64, s: u64) -> PathSpec { PathSpec { fwd: LinkConfig { loss, delay_us: d * 1000, rate_bps: r * 1_000_000, seed: s, ..Default::default() }, rev: LinkConfig { delay_us: d * 1000, seed: s + 1, ..Default::default() }, cut_at_us: None } }
fn main() {
    for (label, paths) in [("clean, equal delay", vec![p(0.0, 25, 20, 1), p(0.0, 25, 10, 3)]), ("clean, 25 vs 45 ms", vec![p(0.0, 25, 20, 1), p(0.0, 45, 10, 3)]), ("lossy, 25 vs 45 ms", vec![p(0.03, 25, 20, 1), p(0.01, 45, 10, 3)])] {
        let r = run_multipath(Config { mode: Mode::Fountain, cc: CcKind::Model, ..Default::default() }, &paths, 20_000_000, 300_000_000);
        println!("{label:<20} {:>5.1} Mbit/s overhead {:>5.1}% per path {:?} drops {:?} repairs[react,proact,timeout,spare,deadline] {:?} loss_est {:.3}
   {:?}", r.goodput_bps / 1e6, r.overhead * 100.0, r.per_path_sent, r.per_path_drops, r.sender.repair_why, r.sender.loss_est, r.sender);
    }
}
