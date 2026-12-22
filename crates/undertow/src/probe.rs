//! `undertow probe`: measure a real path (loss each way, loss bursts, RTT, jitter) and say
//! whether coded sending would help it.
//! Probe packet: "FLPR" | seq u32 | client send time u64 | server receive count u32 | padding.
use crate::args::Args;
use ut_core::clock::now_us;
use std::net::UdpSocket;
use std::time::Duration;

const LEN: usize = 200;

pub fn run(a: &Args) -> Result<(), String> {
    match a.pos.get(1).map(|s| s.as_str()) {
        Some("server") => server(a),
        Some("client") => client(a),
        _ => Err("usage: undertow probe server --listen ADDR | undertow probe client --to ADDR [--secs 10] [--pps 100]".into()),
    }
}

fn server(a: &Args) -> Result<(), String> {
    let listen = a.addr("listen")?;
    let sock = UdpSocket::bind(listen).map_err(|e| format!("{listen}: {e}"))?;
    println!("probe server on {listen} (Ctrl+C to stop)");
    let mut buf = [0u8; 2048];
    let mut count = 0u32;
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        if n != LEN || &buf[..4] != b"FLPR" { continue; }
        count = count.wrapping_add(1);
        buf[16..20].copy_from_slice(&count.to_be_bytes());
        let _ = sock.send_to(&buf[..n], from);
    }
}

fn pct(v: &mut [f64], p: f64) -> f64 { if v.is_empty() { return 0.0; } v.sort_by(|a, b| a.partial_cmp(b).unwrap()); v[((v.len() - 1) as f64 * p).round() as usize] }

fn client(a: &Args) -> Result<(), String> {
    let to = a.addr("to")?;
    let secs = a.float("secs", 10.0)?.clamp(1.0, 600.0);
    let pps = a.float("pps", 100.0)?.clamp(1.0, 5000.0);
    let sock = UdpSocket::bind(if to.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }).map_err(|e| e.to_string())?;
    sock.set_nonblocking(true).map_err(|e| e.to_string())?;
    let total = (secs * pps) as u32;
    let gap = (1e6 / pps) as u64;
    println!("probing {to}: {total} packets over {secs:.0} s ...");
    let mut got = vec![false; total as usize];
    let mut rtts = Vec::new();
    let mut server_count = 0u32;
    let mut buf = [0u8; 2048];
    let t0 = now_us();
    let mut sent = 0u32;
    let end = t0 + (secs * 1e6) as u64 + 2_000_000; // wait 2 s for stragglers
    while now_us() < end {
        let now = now_us();
        while sent < total && t0 + sent as u64 * gap <= now {
            let mut p = [0u8; LEN];
            p[..4].copy_from_slice(b"FLPR");
            p[4..8].copy_from_slice(&sent.to_be_bytes());
            p[8..16].copy_from_slice(&now_us().to_be_bytes());
            let _ = sock.send_to(&p, to);
            sent += 1;
        }
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, _)) if n == LEN && &buf[..4] == b"FLPR" => {
                    let seq = u32::from_be_bytes(buf[4..8].try_into().unwrap()) as usize;
                    let ts = u64::from_be_bytes(buf[8..16].try_into().unwrap());
                    server_count = server_count.max(u32::from_be_bytes(buf[16..20].try_into().unwrap()));
                    if seq < got.len() && !got[seq] { got[seq] = true; rtts.push((now_us() - ts) as f64 / 1000.0); }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    let back = rtts.len() as u32;
    if back == 0 { return Err(format!("no replies from {to}: is `undertow probe server` running there, and is UDP allowed?")); }
    let fwd_loss = 1.0 - server_count.min(sent) as f64 / sent as f64;
    let total_loss = 1.0 - back as f64 / sent as f64;
    let rev_loss = if server_count > 0 { 1.0 - back as f64 / server_count.min(sent) as f64 } else { 0.0 };
    let (mut bursts, mut run) = (Vec::new(), 0u32);
    for &g in &got { if !g { run += 1 } else if run > 0 { bursts.push(run); run = 0; } }
    if run > 0 { bursts.push(run); }
    let mean_burst = if bursts.is_empty() { 0.0 } else { bursts.iter().sum::<u32>() as f64 / bursts.len() as f64 };
    let jitter = if rtts.len() > 1 { rtts.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>() / (rtts.len() - 1) as f64 } else { 0.0 };
    let mut r = rtts.clone();
    println!("RTT ms: p50 {:.1}  p90 {:.1}  p99 {:.1}  max {:.1}   jitter {:.1}", pct(&mut r, 0.5), pct(&mut r, 0.9), pct(&mut r, 0.99), pct(&mut r, 1.0), jitter);
    println!("loss: there {:.2}%  back {:.2}%  round trip {:.2}%   mean loss burst {:.1} packets", fwd_loss * 100.0, rev_loss.max(0.0) * 100.0, total_loss * 100.0, mean_burst);
    let worst = fwd_loss.max(rev_loss);
    let verdict = if worst >= 0.01 {
        format!("this path loses {:.1}% of packets: coded sending (undertow send / tunnel) should help, most against TCP-style senders", worst * 100.0)
    } else if worst >= 0.002 {
        "light loss: coded sending may smooth out occasional stalls, but expect small gains".to_string()
    } else {
        "clean path: coded sending cannot help much here; if it feels slow, look at bandwidth or queueing (bufferbloat) instead".to_string()
    };
    println!("verdict: {verdict}");
    Ok(())
}
