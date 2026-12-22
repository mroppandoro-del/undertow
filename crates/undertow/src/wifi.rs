//! `undertow wifi`: is the Wi-Fi itself dropping packets or spiking in delay, and what would that
//! do to a game or a video stream? Needs one device: it times small queries to the router (home
//! routers answer DNS), which crosses only the hop between this PC and the router. Nothing is
//! installed or changed; Wi-Fi details come from read-only system commands
//! (`netsh wlan show interfaces` on Windows, `system_profiler SPAirPortDataType` on macOS).
//!
//! If the router doesn't answer DNS, run `undertow wifi echo` on a device plugged into the router
//! and check against it with `--peer ADDR`.

use crate::args::Args;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::process::Command;
use std::time::{Duration, Instant};

pub fn run(a: &Args) -> Result<(), String> {
    if a.pos.get(1).map(|s| s.as_str()) == Some("echo") {
        let listen = a.get("listen").unwrap_or("0.0.0.0:9302");
        let s = UdpSocket::bind(listen).map_err(|e| format!("bind {listen}: {e}"))?;
        println!("echoing on {listen}; check from the Wi-Fi device with: undertow wifi --peer <this machine's IP>:{}", s.local_addr().map(|a| a.port()).unwrap_or(9302));
        let mut b = [0u8; 2048];
        loop { if let Ok((n, from)) = s.recv_from(&mut b) { let _ = s.send_to(&b[..n], from); } }
    }
    let secs = a.float("secs", 20.0)?;
    let pps = a.float("pps", 100.0)?;
    let size = a.float("size", 300.0)? as usize;
    let (target, kind) = if let Some(p) = a.get("peer") {
        (p.parse::<SocketAddr>().map_err(|e| format!("--peer {p}: {e}"))?, Kind::Echo)
    } else {
        let ip = match a.get("router") { Some(r) => r.parse::<IpAddr>().map_err(|e| format!("--router {r}: {e}"))?, None => default_gateway().ok_or("couldn't find the router's address; give it with --router 192.168.1.1")? };
        (SocketAddr::new(ip, 53), Kind::Dns)
    };
    if let Some(w) = wifi_info() { println!("{}", w.describe()); } else { println!("Wi-Fi details: not available (wired, or not reported on this system)"); }
    println!("Timing {} small packets to {} over {secs:.0} s ({pps:.0}/s)...", (secs * pps) as u32, if kind == Kind::Dns { format!("the router ({})", target.ip()) } else { target.to_string() });
    let rtts = measure(target, kind, secs, pps, size)?;
    let r = analyze(&rtts, pps);
    println!("{}", r.describe());
    println!("\n{}", verdict(&r, wifi_info().as_ref()));
    Ok(())
}

/// The check for the app's page: details, result and verdict as text.
pub fn check_router(secs: f64) -> Result<String, String> {
    let ip = default_gateway().ok_or("Couldn't find your router. Are you connected?")?;
    let info = wifi_info();
    let r = analyze(&measure(SocketAddr::new(ip, 53), Kind::Dns, secs, 100.0, 300)?, 100.0);
    Ok(format!("{}{}\n\n{}", info.as_ref().map(|w| w.describe() + "\n").unwrap_or_default(), r.describe().trim_start(), verdict(&r, info.as_ref())))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Dns, Echo }

/// A DNS query for a name the router has cached (example.com, A), padded with an EDNS(0)
/// padding option (RFC 7830) to about `size` bytes so it is a realistic packet, not a tiny one.
fn dns_query(id: u16, size: usize) -> Vec<u8> {
    let mut q = Vec::with_capacity(size.max(64));
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 1]); // RD; 1 question, 1 additional
    q.extend_from_slice(b"\x07example\x03com\x00\x00\x01\x00\x01");
    let pad = size.saturating_sub(q.len() + 15).min(1000);
    q.extend_from_slice(&[0, 0x00, 0x29, 0x04, 0xd0, 0, 0, 0, 0]); // OPT, 1232-byte UDP size
    q.extend_from_slice(&((4 + pad) as u16).to_be_bytes());
    q.extend_from_slice(&[0x00, 0x0c]);
    q.extend_from_slice(&(pad as u16).to_be_bytes());
    q.resize(q.len() + pad, 0);
    q
}

/// Send `secs * pps` numbered packets at an even pace and time each answer. Returns one entry
/// per packet: the round trip in microseconds, or None if no answer came within 1 s.
pub fn measure(target: SocketAddr, kind: Kind, secs: f64, pps: f64, size: usize) -> Result<Vec<Option<u64>>, String> {
    let bind = if target.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let s = UdpSocket::bind(bind).map_err(|e| e.to_string())?;
    s.set_nonblocking(true).map_err(|e| e.to_string())?;
    let n = ((secs * pps) as usize).clamp(10, 60_000);
    let gap = Duration::from_secs_f64(1.0 / pps.max(1.0));
    let warm = 5usize; // the first answers may be fetched from upstream; not part of the result
    let total = n + warm;
    let mut sent_at: Vec<Option<Instant>> = vec![None; total];
    let mut rtt: Vec<Option<u64>> = vec![None; total];
    let mut b = [0u8; 2048];
    let start = Instant::now();
    let mut drain = |sent_at: &[Option<Instant>], rtt: &mut [Option<u64>]| {
        while let Ok((len, from)) = s.recv_from(&mut b) {
            if from.ip() != target.ip() { continue; }
            let i = match kind {
                Kind::Dns if len >= 12 && b[2] & 0x80 != 0 => u16::from_be_bytes([b[0], b[1]]) as usize,
                Kind::Echo if len >= 4 => u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize,
                _ => continue,
            };
            if let Some(Some(t)) = sent_at.get(i) {
                if rtt[i].is_none() { rtt[i] = Some(t.elapsed().as_micros() as u64); }
            }
        }
    };
    for i in 0..total {
        let pkt = match kind {
            Kind::Dns => dns_query(i as u16, size),
            Kind::Echo => { let mut p = (i as u32).to_be_bytes().to_vec(); p.resize(size.max(4), 0x5a); p }
        };
        sent_at[i] = Some(Instant::now());
        let _ = s.send_to(&pkt, target);
        let due = start + gap * (i as u32 + 1);
        while Instant::now() < due { drain(&sent_at, &mut rtt); std::thread::sleep(Duration::from_micros(500)); }
        if i == warm + (pps as usize).max(20) && rtt[..i].iter().all(|r| r.is_none()) {
            return Err(match kind {
                Kind::Dns => format!("the router ({}) doesn't answer. Run `undertow wifi echo` on a PC plugged into the router and use --peer <its IP>:9302", target.ip()),
                Kind::Echo => format!("no answers from {target}: is `undertow wifi echo` running there, and is UDP allowed through its firewall?"),
            });
        }
    }
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end { drain(&sent_at, &mut rtt); std::thread::sleep(Duration::from_millis(1)); }
    Ok(rtt[warm..].iter().map(|r| r.filter(|&us| us < 1_000_000)).collect())
}

/// What the measurement means.
#[derive(Debug, Clone)]
pub struct Report {
    pub sent: usize,
    pub lost: usize,
    /// Loss events (runs of consecutive losses) and the longest run.
    pub loss_events: usize,
    pub longest_run: usize,
    pub p50_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    /// Delay spikes: runs of answers far slower than usual (what a game feels as a lag spike).
    pub spikes: usize,
    pub minutes: f64,
}

impl Report {
    pub fn loss(&self) -> f64 { self.lost as f64 / self.sent.max(1) as f64 }
    /// Things a game or a stream would feel, per minute: loss events plus delay spikes.
    pub fn hiccups_per_min(&self) -> f64 { (self.loss_events + self.spikes) as f64 / self.minutes.max(1e-9) }
    pub fn describe(&self) -> String {
        format!(
            "\nResult\n  lost:        {:.2}% ({} of {}), in {} separate drops, longest {} in a row\n  delay:       usually {:.1} ms, slowest 1% {:.1} ms, worst {:.0} ms\n  lag spikes:  {} (answers far slower than usual)\n  hiccups:     {:.1} per minute (drops + spikes)",
            self.loss() * 100.0, self.lost, self.sent, self.loss_events, self.longest_run,
            self.p50_ms, self.p99_ms, self.max_ms, self.spikes, self.hiccups_per_min())
    }
}

pub fn analyze(rtts: &[Option<u64>], pps: f64) -> Report {
    let sent = rtts.len();
    let lost = rtts.iter().filter(|r| r.is_none()).count();
    let (mut events, mut longest, mut run) = (0, 0, 0);
    for r in rtts {
        if r.is_none() { run += 1; if run == 1 { events += 1; } longest = longest.max(run); } else { run = 0; }
    }
    let mut v: Vec<u64> = rtts.iter().flatten().copied().collect();
    v.sort_unstable();
    let pct = |p: f64| if v.is_empty() { 0.0 } else { v[((v.len() - 1) as f64 * p) as usize] as f64 / 1000.0 };
    let (p50, p99, max) = (pct(0.5), pct(0.99), v.last().map_or(0.0, |&m| m as f64 / 1000.0));
    let limit = (p50 * 3.0).max(p50 + 30.0);
    let mut spikes = 0;
    let mut inside = false;
    for r in rtts {
        match r {
            Some(us) if *us as f64 / 1000.0 > limit => { if !inside { spikes += 1; } inside = true; }
            Some(_) => inside = false,
            None => {}
        }
    }
    Report { sent, lost, loss_events: events, longest_run: longest, p50_ms: p50, p99_ms: p99, max_ms: max, spikes, minutes: sent as f64 / pps.max(1.0) / 60.0 }
}

/// Plain-language verdict and what to try, cheapest first.
pub fn verdict(r: &Report, w: Option<&WifiInfo>) -> String {
    let mut out = String::new();
    let h = r.hiccups_per_min();
    let clean = r.loss() < 0.005 && r.spikes == 0 && r.p99_ms < 30.0;
    if clean {
        out.push_str("Verdict: your Wi-Fi is fine. If games or streams still lag, the problem is further out:\nthe internet provider, the route to the game's servers, or something else on the network\ndownloading at the same time.");
        return out;
    }
    out.push_str(&format!("Verdict: the Wi-Fi itself is causing about {h:.0} hiccups a minute."));
    if r.loss() >= 0.002 {
        out.push_str(&format!(" {:.1}% of packets vanish", r.loss() * 100.0));
        if r.longest_run >= 3 { out.push_str(&format!(", sometimes {} in a row (bursts)", r.longest_run)); }
        out.push_str(". In cloud gaming each drop is a smear or a stutter in the picture.");
    }
    if r.spikes > 0 { out.push_str(&format!(" {} times the delay jumped to {:.0}+ ms: that's a lag spike in a game.", r.spikes, (r.p50_ms * 3.0).max(r.p50_ms + 30.0))); }
    out.push_str("\n\nWhat to try, cheapest first:");
    let mut tips = Vec::new();
    if let Some(w) = w {
        if w.band.as_deref().is_some_and(|b| b.starts_with("2.4") || b.starts_with("2,4")) { tips.push("Switch to the router's 5 GHz network: 2.4 GHz is crowded and slow.".to_string()); }
        if w.signal.is_some_and(|s| s < 70) { tips.push(format!("Signal is {}%: move closer to the router or remove walls/obstacles in between.", w.signal.unwrap())); }
    }
    tips.push("Use an Ethernet cable if at all possible: it removes this whole problem.".into());
    tips.push("Pause downloads, updates and streams on other devices while playing.".into());
    for (i, t) in tips.iter().enumerate() { out.push_str(&format!("\n  {}. {t}", i + 1)); }
    out
}

/// The router's address from the system routing table (read-only).
pub fn default_gateway() -> Option<IpAddr> {
    if cfg!(windows) {
        let o = Command::new("route").args(["print", "-4", "0.0.0.0"]).output().ok()?;
        let text = String::from_utf8_lossy(&o.stdout);
        let mut best: Option<(u32, IpAddr)> = None;
        for line in text.lines() {
            let t: Vec<&str> = line.split_whitespace().collect();
            if t.len() >= 5 && t[0] == "0.0.0.0" && t[1] == "0.0.0.0" {
                if let (Ok(gw), Ok(metric)) = (t[2].parse::<IpAddr>(), t[4].parse::<u32>()) {
                    if best.map_or(true, |b| metric < b.0) { best = Some((metric, gw)); }
                }
            }
        }
        best.map(|b| b.1)
    } else {
        // Linux: `ip route`; macOS and BSD: `netstat -rn` (no `ip` there).
        for (cmd, args) in [("ip", &["route", "show", "default"][..]), ("netstat", &["-rn"][..])] {
            if let Ok(o) = Command::new(cmd).args(args).output() {
                if let Some(g) = parse_gateway(&String::from_utf8_lossy(&o.stdout)) { return Some(g); }
            }
        }
        None
    }
}

/// The IPv4 default gateway in `ip route` ("default via X dev ...") or `netstat -rn`
/// ("default  X  UGScg  en0") output.
pub fn parse_gateway(text: &str) -> Option<IpAddr> {
    text.lines().find_map(|l| {
        let t: Vec<&str> = l.split_whitespace().collect();
        if t.first() != Some(&"default") && t.first() != Some(&"0.0.0.0") { return None; }
        let g = if t.get(1) == Some(&"via") { t.get(2)? } else { t.get(1)? };
        g.parse::<std::net::Ipv4Addr>().ok().map(IpAddr::V4)
    })
}

/// What Windows reports about the current Wi-Fi connection.
#[derive(Debug, Default, Clone)]
pub struct WifiInfo { pub signal: Option<u32>, pub rssi: Option<i32>, pub band: Option<String>, pub channel: Option<u32>, pub radio: Option<String>, pub rx_mbit: Option<f64>, pub tx_mbit: Option<f64> }

impl WifiInfo {
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(s) = self.signal { parts.push(format!("signal {s}%{}", self.rssi.map(|r| format!(" ({r} dBm)")).unwrap_or_default())); }
        if let Some(b) = &self.band { parts.push(b.clone()); }
        if let Some(c) = self.channel { parts.push(format!("channel {c}")); }
        if let Some(r) = &self.radio { parts.push(r.clone()); }
        match (self.rx_mbit, self.tx_mbit) {
            (Some(rx), Some(tx)) => parts.push(format!("link speed {rx:.0}/{tx:.0} Mbit/s")),
            (None, Some(tx)) => parts.push(format!("link speed {tx:.0} Mbit/s")),
            _ => {}
        }
        format!("Wi-Fi: {}", parts.join(", "))
    }
}

/// Parse `netsh wlan show interfaces` without depending on the system language: values are
/// recognised by shape (a "%" for signal, "GHz" for band, "802.11" for radio type).
pub fn parse_netsh(text: &str) -> Option<WifiInfo> {
    let mut w = WifiInfo::default();
    let mut rates = Vec::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(" : ").or_else(|| line.split_once(": ")) else { continue };
        let (k, v) = (k.trim().to_lowercase(), v.trim());
        if k == "signal" { w.signal = v.trim_end_matches('%').trim().parse().ok(); }
        else if k == "rssi" { w.rssi = v.parse().ok(); }
        else if v.ends_with("GHz") && w.band.is_none() { w.band = Some(v.to_string()); }
        else if k.starts_with("chan") || k.starts_with("canal") || k.starts_with("kanal") { w.channel = v.parse().ok(); }
        else if v.starts_with("802.11") { w.radio = Some(v.to_string()); }
        else if k.contains("mbit") || k.contains("mbps") { if let Ok(r) = v.replace(',', ".").parse::<f64>() { rates.push(r); } }
    }
    if rates.len() >= 2 { w.rx_mbit = Some(rates[0]); w.tx_mbit = Some(rates[1]); }
    (w.signal.is_some() || w.band.is_some()).then_some(w)
}

/// Parse the "Current Network Information" part of macOS `system_profiler SPAirPortDataType`.
/// macOS gives RSSI in dBm; it is turned into a 0-100% signal the same way Windows does
/// (2 x (dBm + 100)).
pub fn parse_system_profiler(text: &str) -> Option<WifiInfo> {
    let start = text.find("Current Network Information:")?;
    let rest = &text[start..];
    let end = rest.find("Other Local Wi-Fi Networks:").unwrap_or(rest.len());
    let mut w = WifiInfo::default();
    for line in rest[..end].lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "PHY Mode" => w.radio = Some(v.to_string()),
            "Channel" => {
                w.channel = v.split_whitespace().next().and_then(|c| c.parse().ok());
                w.band = ["2GHz", "5GHz", "6GHz"].iter().find(|b| v.contains(*b)).map(|b| if *b == "2GHz" { "2.4 GHz".to_string() } else { format!("{} GHz", &b[..1]) });
            }
            "Signal / Noise" => {
                w.rssi = v.split_whitespace().next().and_then(|r| r.parse().ok());
                w.signal = w.rssi.map(|r: i32| (2 * (r + 100)).clamp(0, 100) as u32);
            }
            "Transmit Rate" => w.tx_mbit = v.parse().ok(),
            _ => {}
        }
    }
    (w.signal.is_some() || w.band.is_some()).then_some(w)
}

pub fn wifi_info() -> Option<WifiInfo> {
    if cfg!(windows) {
        let o = Command::new("netsh").args(["wlan", "show", "interfaces"]).output().ok()?;
        parse_netsh(&String::from_utf8_lossy(&o.stdout))
    } else if cfg!(target_os = "macos") {
        let o = Command::new("system_profiler").arg("SPAirPortDataType").output().ok()?;
        parse_system_profiler(&String::from_utf8_lossy(&o.stdout))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ut_impair::{LinkConfig, Relay};

    #[test]
    fn analysis_counts_drops_runs_and_spikes() {
        let mut v: Vec<Option<u64>> = vec![Some(3_000); 1000];
        for i in [10, 11, 12, 500] { v[i] = None; }
        for i in [700, 701] { v[i] = Some(80_000); }
        let r = analyze(&v, 100.0);
        assert_eq!((r.lost, r.loss_events, r.longest_run, r.spikes), (4, 2, 3, 1));
        assert!((r.p50_ms - 3.0).abs() < 0.01);
        assert!(verdict(&r, None).contains("hiccups"));
        let clean = analyze(&vec![Some(2_000); 1000], 100.0);
        assert!(verdict(&clean, None).contains("is fine"));
    }

    #[test]
    fn netsh_parsing_works_in_english_and_french() {
        let fr = "    Bande                   : 5 GHz\n    Canal                : 40\n    Type de radio             : 802.11ac\n    Réception (Mbits/s)    : 866.7\n    Transmission (Mbits/s)   : 650\n    Signal                 : 96% \n    Rssi                   : -44\n";
        let w = parse_netsh(fr).unwrap();
        assert_eq!((w.signal, w.rssi, w.channel), (Some(96), Some(-44), Some(40)));
        assert_eq!(w.band.as_deref(), Some("5 GHz"));
        let en = "    Band                   : 2.4 GHz\n    Channel                : 6\n    Radio type             : 802.11n\n    Receive rate (Mbps)    : 72\n    Transmit rate (Mbps)   : 72\n    Signal                 : 41%\n";
        let w = parse_netsh(en).unwrap();
        assert_eq!((w.signal, w.channel, w.rx_mbit), (Some(41), Some(6), Some(72.0)));
        let v = verdict(&analyze(&vec![None; 50].into_iter().chain(vec![Some(2_000); 950]).collect::<Vec<_>>(), 100.0), Some(&w));
        assert!(v.contains("5 GHz") && v.contains("41%"), "{v}");
    }

    /// A fake router answering DNS behind a lossy link: the checker must see the loss.
    #[test]
    fn measures_loss_through_a_bad_link() {
        let dns = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = dns.local_addr().unwrap();
        std::thread::spawn(move || { let mut b = [0u8; 2048]; loop { if let Ok((n, f)) = dns.recv_from(&mut b) { b[2] |= 0x80; let _ = dns.send_to(&b[..n.min(64)], f); } } });
        let relay = Relay::spawn("127.0.0.1:0".parse().unwrap(), at,
            LinkConfig { loss: 0.05, burst: 2.0, delay_us: 2_000, seed: 5, ..Default::default() },
            LinkConfig { delay_us: 2_000, seed: 6, ..Default::default() }).unwrap();
        let rtts = measure(relay.local_addr(), Kind::Dns, 3.0, 200.0, 300).unwrap();
        let r = analyze(&rtts, 200.0);
        relay.stop();
        assert!(r.loss() > 0.02 && r.loss() < 0.10, "loss {}", r.loss());
        assert!(r.p50_ms >= 3.5 && r.p50_ms < 20.0, "p50 {}", r.p50_ms);
        assert!(dns_query(7, 300).len() >= 280);
    }

    #[test]
    fn mac_and_linux_parsing() {
        let sp = "Wi-Fi:\n\n      Software Versions:\n          CoreWLAN: 16.0\n      Interfaces:\n        en0:\n          Card Type: Wi-Fi  (0x14E4, 0x4387)\n          Status: Connected\n          Current Network Information:\n            <redacted>:\n              PHY Mode: 802.11ax\n              Channel: 149 (5GHz, 80MHz)\n              Country Code: FR\n              Network Type: Infrastructure\n              Security: WPA2 Personal\n              Signal / Noise: -58 dBm / -94 dBm\n              Transmit Rate: 576\n              MCS Index: 5\n          Other Local Wi-Fi Networks:\n            Neighbour:\n              Channel: 6 (2GHz, 20MHz)\n              Signal / Noise: -80 dBm / -94 dBm\n";
        let w = parse_system_profiler(sp).unwrap();
        assert_eq!((w.channel, w.rssi, w.signal, w.tx_mbit), (Some(149), Some(-58), Some(84), Some(576.0)));
        assert_eq!(w.band.as_deref(), Some("5 GHz"));
        assert_eq!(w.radio.as_deref(), Some("802.11ax"));
        assert!(w.describe().contains("link speed 576 Mbit/s"));
        let mac_netstat = "Routing tables\n\nInternet:\nDestination        Gateway            Flags               Netif Expire\ndefault            192.168.1.254      UGScg                 en0\n127                127.0.0.1          UCS                   lo0\n\nInternet6:\ndefault            fe80::%utun0       UGcIg               utun0\n";
        assert_eq!(parse_gateway(mac_netstat), Some("192.168.1.254".parse().unwrap()));
        assert_eq!(parse_gateway("default via 10.0.0.1 dev wlan0 proto dhcp metric 600\n"), Some("10.0.0.1".parse().unwrap()));
    }
}
