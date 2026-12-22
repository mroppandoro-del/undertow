//! `undertow selftest`: a few quick simulator checks with PASS/FAIL lines.
use ut_impair::LinkConfig;
use ut_net::sim::{run, SimConfig, SimResult, Workload};
use ut_net::{CcKind, Config, Mode};

fn sim(mode: Mode, cc: CcKind, loss: f64) -> SimResult {
    let fwd = LinkConfig { loss, delay_us: 25_000, rate_bps: 20_000_000, seed: 5, ..Default::default() };
    let rev = LinkConfig { delay_us: 25_000, seed: 6, ..Default::default() };
    run(&SimConfig { cfg: Config { mode, cc, ..Default::default() }, fwd, rev, workload: Workload::Bulk { bytes: 2_000_000 }, max_time_us: 60_000_000 })
}

pub fn run_all() -> bool {
    let mut ok = true;
    let mut check = |name: &str, pass: bool, detail: String| {
        println!("{} {name}: {detail}", if pass { "PASS" } else { "FAIL" });
        ok &= pass;
    };
    let f0 = sim(Mode::Fountain, CcKind::Model, 0.0);
    check("clean link, fountain delivers every byte", f0.verified, format!("{:.1} Mbit/s, overhead {:.1}%", f0.goodput_bps / 1e6, f0.overhead * 100.0));
    let a0 = sim(Mode::Arq, CcKind::Model, 0.0);
    check("clean link, fountain costs about the same as resend", f0.overhead <= a0.overhead + 0.02, format!("{:.1}% vs {:.1}%", f0.overhead * 100.0, a0.overhead * 100.0));
    let f5 = sim(Mode::Fountain, CcKind::Model, 0.05);
    let r5 = sim(Mode::Arq, CcKind::LossBased, 0.05);
    check("5% loss, fountain delivers every byte", f5.verified, format!("{:.1} Mbit/s", f5.goodput_bps / 1e6));
    check("5% loss, fountain >= 1.5x TCP-style resend", f5.goodput_bps >= 1.5 * r5.goodput_bps, format!("{:.1} vs {:.1} Mbit/s", f5.goodput_bps / 1e6, r5.goodput_bps / 1e6));
    {
        use ut_net::multipath::{run_multipath, PathSpec};
        let a = PathSpec { fwd: LinkConfig { loss: 0.03, delay_us: 25_000, rate_bps: 20_000_000, seed: 1, ..Default::default() }, rev: LinkConfig { delay_us: 25_000, seed: 2, ..Default::default() }, cut_at_us: Some(1_000_000) };
        let b = PathSpec { fwd: LinkConfig { loss: 0.01, delay_us: 45_000, rate_bps: 10_000_000, seed: 3, ..Default::default() }, rev: LinkConfig { delay_us: 45_000, seed: 4, ..Default::default() }, cut_at_us: None };
        let m = run_multipath(Config { mode: Mode::Fountain, cc: CcKind::Model, ..Default::default() }, &[a, b], 5_000_000, 60_000_000);
        check("two routes, one dies mid-transfer, every byte arrives", m.verified, format!("{:.1} Mbit/s, longest pause {} ms", m.goodput_bps / 1e6, m.max_gap_us / 1000));
    }
    let again = sim(Mode::Fountain, CcKind::Model, 0.05);
    check("simulator is deterministic", again.completion_us == f5.completion_us && again.wire_bytes == f5.wire_bytes, String::new());
    ok
}
