//! `undertow send` / `undertow recv`: move a real file over UDP with coded (or ARQ) sending.
//! Symbol 0 carries a header: "FLNK" | file length u64 | name length u16 | name.
use crate::args::Args;
use ut_core::clock::now_us;
use ut_net::{udp, CcKind, Config, Mode, Receiver, Sender};
use std::io::{Read, Write};
use std::net::UdpSocket;

const SYM: usize = 1200;

pub fn parse_mode(a: &Args) -> Result<(Mode, CcKind), String> {
    let mode = match a.get("mode").unwrap_or("fountain") { "fountain" => Mode::Fountain, "arq" => Mode::Arq, m => return Err(format!("--mode: '{m}' (use fountain or arq)")) };
    let cc = match a.get("cc").unwrap_or("model") {
        "model" => CcKind::Model,
        "loss" => CcKind::LossBased,
        c if c.starts_with("fixed:") => CcKind::Fixed { rate_bps: (c[6..].trim_end_matches("mbit").parse::<f64>().map_err(|_| "--cc fixed:RATE (Mbit/s)")? * 1e6) as u64 },
        c => return Err(format!("--cc: '{c}' (use model, loss or fixed:RATE)")),
    };
    Ok((mode, cc))
}

pub fn send(a: &Args) -> Result<(), String> {
    let path = a.pos.get(1).ok_or("usage: undertow send FILE --to ADDR[,ADDR...] [--via LOCAL_IP[,LOCAL_IP...]] [--mode fountain|arq] [--cc model|loss|fixed:MBIT]")?;
    let paths = build_paths(a)?;
    let to = paths[0].dest;
    let (mode, cc) = parse_mode(a)?;
    // With --twin DIR the file is coded against the twin memory shared with the receiver, and
    // only the frame crosses the link. Without it, the file's bytes are sent as they are.
    let twin = twin_open(a, "send")?;
    let file_len = std::fs::metadata(path).map_err(|e| format!("{path}: {e}"))?.len();
    let (mut f, len, magic, mut twin_state): (Box<dyn Read>, u64, &[u8; 4], Option<(ut_twin::Twin, std::path::PathBuf)>) = match twin {
        Some((mut t, state_path)) => {
            let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            let frame = t.pack(&data);
            println!("twin: {} bytes -> {} bytes to send ({:.1}x smaller; twin has learned {} MB)", data.len(), frame.len(), data.len() as f64 / frame.len().max(1) as f64, t.learned() / 1_000_000);
            let n = frame.len() as u64;
            (Box::new(std::io::Cursor::new(frame)), n, b"FLNT", Some((t, state_path)))
        }
        None => (Box::new(std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?), file_len, b"FLNK", None),
    };
    let name = std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let name = &name.as_bytes()[..name.len().min(SYM - 14)];
    let mut s = Sender::new(Config { mode, cc, symbol_size: SYM, ..Default::default() }, now_us());
    let mut first = true;
    let mut sent = 0u64;
    let t0 = now_us();
    let mut next = |b: &mut Vec<u8>| -> bool {
        if first {
            first = false;
            b.extend_from_slice(magic);
            b.extend_from_slice(&len.to_be_bytes());
            b.extend_from_slice(&(name.len() as u16).to_be_bytes());
            b.extend_from_slice(name);
            return true;
        }
        if sent >= len { return false; }
        b.resize(SYM, 0);
        let n = f.read(&mut b[..]).unwrap_or(0);
        if n == 0 { return false; }
        b.truncate(n);
        sent += n as u64;
        true
    };
    let deadline = now_us() + 600_000_000;
    if paths.len() == 1 {
        println!("sending {} ({} bytes) to {to} as {:?} + {:?}", path, len, mode, cc);
        let p = paths.into_iter().next().unwrap();
        udp::run_sender(&p.sock, p.dest, &mut s, &mut next, &mut |_| now_us() > deadline).map_err(|e| e.to_string())?;
    } else {
        println!("sending {} ({} bytes) over {} paths as {:?} + {:?}", path, len, paths.len(), mode, cc);
        for (i, p) in paths.iter().enumerate() { println!("  path {i}: {} -> {}", p.sock.local_addr().map(|a| a.to_string()).unwrap_or_default(), p.dest); }
        udp::run_sender_multi(&paths, &mut s, &mut next, &mut |_| now_us() > deadline).map_err(|e| e.to_string())?;
    }
    let st = s.stats();
    let secs = (now_us() - t0) as f64 / 1e6;
    if !s.is_done() { return Err("gave up: the receiver never confirmed (is `undertow recv` running?)".into()); }
    // Only now, with delivery confirmed, does the sending twin keep what it learned.
    if let Some((t, state_path)) = twin_state.take() { std::fs::write(&state_path, t.save()).map_err(|e| format!("{}: {e}", state_path.display()))?; }
    println!("done in {secs:.2} s: {:.1} Mbit/s of file data | packets {} (source {}, repairs {}, resends {}) | overhead {:.1}% | srtt {:.1} ms",
        file_len as f64 * 8.0 / secs / 1e6, st.packets_sent, st.source_sent, st.repair_sent, st.retx_sent,
        (st.bytes_sent as f64 / len.max(1) as f64 - 1.0) * 100.0, st.srtt_us as f64 / 1000.0);
    Ok(())
}

/// Load (or start) the twin memory for one direction from `--twin DIR`.
fn twin_open(a: &Args, role: &str) -> Result<Option<(ut_twin::Twin, std::path::PathBuf)>, String> {
    let Some(dir) = a.get("twin") else { return Ok(None) };
    let dir = std::path::PathBuf::from(if dir.is_empty() { "fountain-twin" } else { dir });
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = a.get("twin-name").unwrap_or("default");
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { return Err("--twin-name: letters, digits, - and _ only".into()); }
    let state_path = dir.join(format!("{name}.{role}.twin"));
    let twin = match std::fs::read(&state_path) {
        Ok(bytes) => ut_twin::Twin::load(&bytes).map_err(|e| format!("{}: {e}", state_path.display()))?,
        Err(_) => ut_twin::Twin::new(16 << 20),
    };
    Ok(Some((twin, state_path)))
}

/// Paths from `--to A[,B...]` and optional `--via LOCAL_IP[,...]`. With one destination and
/// several `--via` addresses, every path goes to the same place through a different adapter.
fn build_paths(a: &Args) -> Result<Vec<udp::UdpPath>, String> {
    use std::net::ToSocketAddrs;
    let to_raw = a.get("to").ok_or("missing --to ADDR")?;
    let dests: Vec<std::net::SocketAddr> = to_raw.split(',').map(|t| t.trim().to_socket_addrs().ok().and_then(|mut x| x.next()).ok_or(format!("--to: cannot resolve '{t}'"))).collect::<Result<_, _>>()?;
    let vias: Vec<&str> = a.get("via").map(|v| v.split(',').map(|x| x.trim()).collect()).unwrap_or_default();
    let n = dests.len().max(vias.len()).max(1);
    if dests.len() > 1 && !vias.is_empty() && vias.len() != dests.len() { return Err("--via must list one local address per --to address".into()); }
    (0..n).map(|i| {
        let dest = dests[i.min(dests.len() - 1)];
        let local = match vias.get(i) { Some(ip) => format!("{ip}:0"), None => if dest.is_ipv6() { "[::]:0".into() } else { "0.0.0.0:0".into() } };
        let sock = UdpSocket::bind(&local).map_err(|e| format!("--via {local}: {e}"))?;
        Ok(udp::UdpPath { sock, dest })
    }).collect()
}

pub fn recv(a: &Args) -> Result<(), String> {
    let listen = a.addr("listen")?;
    let out = a.get("out").ok_or("usage: undertow recv --listen ADDR --out FILE [--mode fountain|arq]")?.to_string();
    let (mode, cc) = parse_mode(a)?;
    let sock = UdpSocket::bind(listen).map_err(|e| format!("{listen}: {e}"))?;
    println!("waiting on {listen} ...");
    let mut r = Receiver::new(Config { mode, cc, symbol_size: SYM, ..Default::default() }, now_us());
    let mut file = std::fs::File::create(&out).map_err(|e| format!("{out}: {e}"))?;
    let mut twin = twin_open(a, "recv")?;
    let mut is_twin = false;
    let mut frame: Vec<u8> = Vec::new();
    let mut total: Option<u64> = None;
    let mut written = 0u64;
    let mut t0 = 0u64;
    let mut err: Option<String> = None;
    let peer = udp::run_receiver(&sock, &mut r, &mut |i, d| {
        if i == 0 {
            t0 = now_us();
            match &d[..4] {
                b"FLNK" => {}
                b"FLNT" => is_twin = true,
                _ => { err = Some("not a fountain file transfer".into()); return; }
            }
            total = Some(u64::from_be_bytes(d[4..12].try_into().unwrap()));
            return;
        }
        let Some(t) = total else { return };
        let n = ((t - written).min(d.len() as u64)) as usize;
        if is_twin { frame.extend_from_slice(&d[..n]); }
        else if file.write_all(&d[..n]).is_err() { err = Some("write failed".into()); }
        written += n as u64;
    }, &mut |_| false).map_err(|e| e.to_string())?;
    if let Some(e) = err { return Err(e); }
    if is_twin {
        let Some((t, state_path)) = twin.as_mut() else { return Err("the sender used --twin; run recv with --twin DIR too".into()) };
        let data = t.unpack(&frame).map_err(|e| format!("twin: {e}. If the memories drifted apart, delete the .twin files on both sides to start fresh."))?;
        file.write_all(&data).map_err(|e| format!("{out}: {e}"))?;
        std::fs::write(&*state_path, t.save()).map_err(|e| format!("{}: {e}", state_path.display()))?;
        println!("twin: {} bytes arrived -> rebuilt {} bytes ({:.1}x)", frame.len(), data.len(), data.len() as f64 / frame.len().max(1) as f64);
        written = data.len() as u64;
    }
    let secs = (now_us() - t0).max(1) as f64 / 1e6;
    let st = r.stats();
    println!("received {written} bytes from {peer} -> {out} in {secs:.2} s ({:.1} Mbit/s) | packets {} (useless {}), inferred lost {}",
        written as f64 * 8.0 / secs / 1e6, st.packets_recv, st.redundant, st.lost_inferred);
    Ok(())
}
