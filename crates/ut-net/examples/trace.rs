use ut_impair::LinkConfig;
use ut_net::sim::{Sim, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode, TxKind};
fn main() {
    let link = LinkConfig { loss: 0.05, burst: 3.0, delay_us: 40_000, rate_bps: 20_000_000, seed: 11, ..Default::default() };
    let rev = LinkConfig { delay_us: 40_000, seed: 12, ..Default::default() };
    let cfg = Config { mode: Mode::Fountain, cc: CcKind::Model, symbol_size: 1000, deadline_us: Some(150_000), ..Default::default() };
    let mut sim = Sim::new(SimConfig { cfg, fwd: link, rev, workload: Workload::Messages { hz: 60, size: 1000, count: 600 }, max_time_us: 20_000_000 });
    let mut t = 0; let mut last_miss = 0;
    while !sim.is_done() && t < 12_000_000 {
        t += 10_000; sim.advance_to(t);
        let ev = sim.drain_events();
        let s = sim.snapshot();
        let lost: Vec<_> = ev.iter().filter(|e| e.rx_us.is_none() && e.kind==TxKind::Source).map(|e| e.sym_idx).collect();
        let reps = ev.iter().filter(|e| e.kind==TxKind::Repair).count();
        if !lost.is_empty() || s.deadline_misses != last_miss || reps > 0 {
            println!("t={:>5}ms lostsrc={:?} repairs_tx={} dofmiss={} dec={} pace={:.2}M srtt={}ms misses={}", t/1000, lost, reps, s.receiver.dof_missing, s.receiver.decoded_upto, s.sender.pacing_bps as f64/1e6, s.sender.srtt_us/1000, s.deadline_misses);
            last_miss = s.deadline_misses;
        }
    }
}
