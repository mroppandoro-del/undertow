//! `undertow relay`: a deliberately bad link between two real UDP endpoints.
use crate::args::Args;
use ut_impair::{LinkConfig, Relay};

pub fn link_from(a: &Args) -> Result<LinkConfig, String> {
    Ok(LinkConfig {
        loss: a.pct("loss", 0.0)? / 100.0,
        burst: a.float("burst", 1.0)?,
        delay_us: (a.ms("delay", 0.0)? * 1000.0) as u64,
        jitter_us: (a.ms("jitter", 0.0)? * 1000.0) as u64,
        rate_bps: (a.mbit("rate", 0.0)? * 1e6) as u64,
        seed: 1,
        ..Default::default()
    })
}

pub fn run(a: &Args) -> Result<(), String> {
    let listen = a.addr("listen")?;
    let to = a.addr("to")?;
    let fwd = link_from(a)?;
    // Both directions get the same impairments (downloads flow back through `rev`), unless
    // --one-way asks for a bad forward direction only.
    let rev = if a.has("one-way") { LinkConfig { delay_us: fwd.delay_us, jitter_us: fwd.jitter_us, seed: 2, ..Default::default() } } else { LinkConfig { seed: 2, ..fwd.clone() } };
    let r = Relay::spawn(listen, to, fwd.clone(), rev).map_err(|e| format!("{listen}: {e}"))?;
    println!("relay {} -> {to}: loss {:.1}% burst {} delay {} ms rate {} {} (Ctrl+C to stop)", r.local_addr(), fwd.loss * 100.0, fwd.burst, fwd.delay_us / 1000,
        if fwd.rate_bps == 0 { "unlimited".to_string() } else { format!("{} Mbit/s", fwd.rate_bps / 1_000_000) }, if a.has("one-way") { "(forward direction only)" } else { "(both directions)" });
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let (f, b) = r.stats();
        println!("fwd: {} in, {} out, lost {} random / {} queue | rev: {} in, {} out", f.offered, f.delivered, f.dropped_random + f.dropped_outage, f.dropped_queue, b.offered, b.delivered);
    }
}
