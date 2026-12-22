//! `undertow bench`: A/B sweep in the simulator. Every row is printed, including ones Fountain loses.
use crate::args::Args;
use ut_impair::LinkConfig;
use ut_net::sim::{run, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode};

const VARIANTS: [(Mode, CcKind, &str); 3] = [(Mode::Fountain, CcKind::Model, "fountain"), (Mode::Arq, CcKind::Model, "resend+model"), (Mode::Arq, CcKind::LossBased, "resend+tcp")];

fn median(mut v: Vec<f64>) -> f64 { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); v[v.len() / 2] }

fn multipath_table() {
    use ut_net::multipath::{run_multipath, PathSpec};
    let wifi = |cut| PathSpec { fwd: LinkConfig { loss: 0.03, burst: 2.0, delay_us: 25_000, jitter_us: 3_000, rate_bps: 20_000_000, seed: 1, ..Default::default() }, rev: LinkConfig { delay_us: 25_000, seed: 2, ..Default::default() }, cut_at_us: cut };
    let cell = |cut| PathSpec { fwd: LinkConfig { loss: 0.01, delay_us: 45_000, jitter_us: 5_000, rate_bps: 10_000_000, seed: 3, ..Default::default() }, rev: LinkConfig { delay_us: 45_000, seed: 4, ..Default::default() }, cut_at_us: cut };
    let cases: Vec<(&str, Vec<PathSpec>)> = vec![
        ("Wi-Fi only (20 Mbit/s, 3% loss)", vec![wifi(None)]),
        ("phone only (10 Mbit/s, 1% loss)", vec![cell(None)]),
        ("both at once", vec![wifi(None), cell(None)]),
        ("both, Wi-Fi dies at 2 s", vec![wifi(Some(2_000_000)), cell(None)]),
    ];
    println!("multipath: 20 MB, simulated Wi-Fi + phone links\n");
    println!("{:<33} | {:>21} | {:>21}", "", "fountain", "resend");
    for (label, paths) in &cases {
        let f = run_multipath(Config { mode: Mode::Fountain, cc: CcKind::Model, ..Default::default() }, paths, 20_000_000, 300_000_000);
        let r = run_multipath(Config { mode: Mode::Arq, cc: CcKind::Model, ..Default::default() }, paths, 20_000_000, 300_000_000);
        let fmt = |x: &ut_net::multipath::MultiResult| if x.verified { format!("{:>5.1} Mbit/s {:>4.0}% xtra", x.goodput_bps / 1e6, x.overhead * 100.0) } else { "did not finish".into() };
        println!("{label:<33} | {:>21} | {:>21}", fmt(&f), fmt(&r));
    }
    println!("\nxtra = extra data sent beyond the file (headers, repairs, resends).");
}

pub fn run_bench(a: &Args) -> Result<(), String> {
    if a.has("multipath") { multipath_table(); return Ok(()); }
    let quick = a.has("quick");
    let bytes = if quick { 2_000_000 } else { 5_000_000 };
    let losses: &[f64] = if quick { &[0.0, 0.02, 0.05, 0.10] } else { &[0.0, 0.01, 0.02, 0.05, 0.10] };
    let bursts: &[f64] = if quick { &[1.0] } else { &[1.0, 4.0] };
    let delays: &[u64] = if quick { &[25] } else { &[10, 50] };
    let seeds: &[u64] = if quick { &[1] } else { &[1, 2, 3] };
    let mut points = Vec::new();
    for &l in losses { for &b in bursts { for &d in delays { points.push((l, b, d)); } } }
    let handles: Vec<_> = points.iter().map(|&(loss, burst, d)| std::thread::spawn(move || {
        VARIANTS.iter().map(|&(mode, cc, _)| {
            let runs: Vec<_> = seeds.iter().map(|&seed| {
                let fwd = LinkConfig { loss, burst, delay_us: d * 1000, rate_bps: 20_000_000, seed, ..Default::default() };
                let rev = LinkConfig { delay_us: d * 1000, seed: seed + 100, ..Default::default() };
                run(&SimConfig { cfg: Config { mode, cc, ..Default::default() }, fwd, rev, workload: Workload::Bulk { bytes }, max_time_us: 300_000_000 })
            }).collect();
            let ok = runs.iter().all(|r| r.verified);
            (median(runs.iter().map(|r| r.goodput_bps / 1e6).collect()), median(runs.iter().map(|r| r.overhead * 100.0).collect()), ok)
        }).collect::<Vec<_>>()
    })).collect();
    let mut csv = String::from("loss_pct,burst,one_way_ms,variant,goodput_mbit,overhead_pct,verified\n");
    println!("bulk {} MB over a 20 Mbit/s link, median of {} seed(s)\n", bytes / 1_000_000, seeds.len());
    println!("{:>6} {:>5} {:>5} | {:>9} {:>13} {:>11} | {:>9} {:>9} | {:>8}", "loss", "burst", "owd", "fountain", "resend+model", "resend+tcp", "vs tcp", "vs model", "ovh f/r");
    for (h, &(loss, burst, d)) in handles.into_iter().zip(points.iter()) {
        let r = h.join().map_err(|_| "bench thread panicked")?;
        for (i, (g, o, ok)) in r.iter().enumerate() {
            csv += &format!("{},{},{},{},{:.3},{:.2},{}\n", loss * 100.0, burst, d, VARIANTS[i].2, g, o, ok);
        }
        let flag = if r[0].2 { "" } else { "  (fountain incomplete!)" };
        let ratio = |i: usize| if r[i].2 { format!("{:.1}x", r[0].0 / r[i].0.max(1e-9)) } else { "stalled".to_string() };
        println!("{:>5.1}% {:>5} {:>3}ms | {:>9.1} {:>13.1} {:>11.1} | {:>9} {:>9} | {:>3.0}/{:<3.0}%{flag}",
            loss * 100.0, burst, d, r[0].0, r[1].0, r[2].0, ratio(2), ratio(1), r[0].1, r[1].1);
    }
    println!("\nvs tcp: Fountain vs resend with TCP-style slow-down on loss (what most traffic does today).");
    println!("vs model: Fountain vs resend with the same loss-tolerant pacing (isolates the coding itself).");
    if let Some(p) = a.get("out") { std::fs::write(p, csv).map_err(|e| format!("{p}: {e}"))?; println!("wrote {p}"); }
    Ok(())
}
