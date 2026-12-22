//! Multipath experiment: Wi-Fi-like + phone-like links, separately and together, with a cut.
use ut_impair::LinkConfig;
use ut_net::multipath::{run_multipath, PathSpec};
use ut_net::{CcKind, Config, Mode};

fn wifi(cut: Option<u64>) -> PathSpec { PathSpec { fwd: LinkConfig { loss: 0.03, burst: 2.0, delay_us: 25_000, jitter_us: 3_000, rate_bps: 20_000_000, seed: 1, ..Default::default() }, rev: LinkConfig { delay_us: 25_000, seed: 2, ..Default::default() }, cut_at_us: cut } }
fn cell(cut: Option<u64>) -> PathSpec { PathSpec { fwd: LinkConfig { loss: 0.01, delay_us: 45_000, jitter_us: 5_000, rate_bps: 10_000_000, seed: 3, ..Default::default() }, rev: LinkConfig { delay_us: 45_000, seed: 4, ..Default::default() }, cut_at_us: cut } }

fn main() {
    let cases: Vec<(&str, Vec<PathSpec>)> = vec![
        ("Wi-Fi only (20M, 3% loss)", vec![wifi(None)]),
        ("phone only (10M, 1% loss)", vec![cell(None)]),
        ("both at once", vec![wifi(None), cell(None)]),
        ("both, Wi-Fi dies at 2 s", vec![wifi(Some(2_000_000)), cell(None)]),
    ];
    for (mode, cc, name) in [(Mode::Fountain, CcKind::Model, "fountain"), (Mode::Arq, CcKind::Model, "resend")] {
        println!("== {name}");
        for (label, paths) in &cases {
            let r = run_multipath(Config { mode, cc, ..Default::default() }, paths, 20_000_000, 300_000_000);
            println!("  {label:<26} {:>5.1} Mbit/s  {:>5.1} s  longest pause {:>5} ms  overhead {:>5.1}%  per path {:?} {}",
                r.goodput_bps / 1e6, r.completion_us as f64 / 1e6, r.max_gap_us / 1000, r.overhead * 100.0, r.per_path_sent,
                if r.verified { "ok" } else { "INCOMPLETE" });
        }
    }
}
