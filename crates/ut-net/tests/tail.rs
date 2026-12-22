//! A transfer whose last repairs are themselves lost must still finish (this once hung forever).
use ut_impair::LinkConfig;
use ut_net::sim::{run, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode};

#[test]
fn lost_tail_repairs_never_hang_a_transfer() {
    let mut hung = vec![];
    for seed in 0..300 {
        let link = |s| LinkConfig { loss: 0.3, burst: 3.0, delay_us: 20_000, rate_bps: 20_000_000, seed: s, ..Default::default() };
        let cfg = Config { mode: Mode::Fountain, cc: CcKind::Model, symbol_size: 1000, ..Default::default() };
        let r = run(&SimConfig { cfg, fwd: link(seed), rev: link(seed + 10_000), workload: Workload::Bulk { bytes: 30_000 }, max_time_us: 20_000_000 });
        if !(r.completed && r.verified) { hung.push(seed); }
    }
    assert!(hung.is_empty(), "{} of 300 never finished: seeds {hung:?}", hung.len());
}
