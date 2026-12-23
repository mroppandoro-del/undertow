//! Relay tests over real UDP sockets on 127.0.0.1 with ephemeral ports. Every wait is bounded.
use ut_impair::{LinkConfig, Relay};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const LOOPBACK_ANY: &str = "127.0.0.1:0";

fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn bind() -> UdpSocket {
    let s = UdpSocket::bind(LOOPBACK_ANY).expect("bind");
    s.set_read_timeout(Some(Duration::from_millis(20))).expect("timeout");
    s
}

fn addr(s: &UdpSocket) -> SocketAddr {
    s.local_addr().expect("local_addr")
}

fn clean(delay_us: u64) -> LinkConfig {
    LinkConfig { delay_us, ..LinkConfig::default() }
}

/// Packet: seq u32 | sent_us u64 | padding.
fn packet(seq: u32, len: usize) -> Vec<u8> {
    let mut p = vec![0u8; len.max(12)];
    p[..4].copy_from_slice(&seq.to_be_bytes());
    p[4..12].copy_from_slice(&now_us().to_be_bytes());
    p
}

fn parse(p: &[u8]) -> Option<(u32, u64)> {
    if p.len() < 12 {
        return None;
    }
    let seq = u32::from_be_bytes(p[..4].try_into().ok()?);
    let sent = u64::from_be_bytes(p[4..12].try_into().ok()?);
    Some((seq, sent))
}

/// Collect packets on `sock` until `want` arrived, `stop` is set, or `max` elapsed.
/// Returns (seq, one-way delay us, len) per packet.
fn collect(sock: UdpSocket, want: usize, max: Duration, stop: Arc<AtomicBool>) -> thread::JoinHandle<Vec<(u32, u64, usize)>> {
    thread::spawn(move || {
        let deadline = Instant::now() + max;
        let mut got = Vec::new();
        let mut buf = [0u8; 2048];
        while got.len() < want && Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
            if let Ok(n) = sock.recv(&mut buf) {
                let at = now_us();
                if let Some((seq, sent)) = parse(&buf[..n]) {
                    got.push((seq, at.saturating_sub(sent), n));
                }
            }
        }
        got
    })
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

#[test]
fn forward_delay_is_accurate() {
    // A busy machine can wake us late and spoil one try; a delay that is really off spoils all
    // three. Lost or early packets are never forgiven.
    assert!((1..=3).any(|_| forward_delay_try()), "too many late packets in three tries");
}

fn forward_delay_try() -> bool {
    const N: usize = 200;
    let sink = bind();
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), clean(20_000), clean(20_000)).unwrap();
    let rx = collect(sink, N, Duration::from_secs(5), Arc::new(AtomicBool::new(false)));
    let client = bind();
    for seq in 0..N as u32 {
        client.send_to(&packet(seq, 200), relay.local_addr()).unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    let got = rx.join().unwrap();
    let stats = relay.stats().0;
    relay.stop();

    assert_eq!(got.len(), N, "all packets delivered");
    let mut d: Vec<u64> = got.iter().map(|g| g.1).collect();
    d.sort_unstable();
    let mean = d.iter().sum::<u64>() as f64 / N as f64;
    let within = d.iter().filter(|&&x| (16_000..=24_000).contains(&x)).count();
    println!(
        "one-way delay (target 20 ms) over {N} pkts: min {:.3} p50 {:.3} mean {:.3} p95 {:.3} p99 {:.3} max {:.3} ms; within 20+-4 ms: {within}/{N}",
        d[0] as f64 / 1e3,
        percentile(&d, 0.5) as f64 / 1e3,
        mean / 1e3,
        percentile(&d, 0.95) as f64 / 1e3,
        percentile(&d, 0.99) as f64 / 1e3,
        d[N - 1] as f64 / 1e3
    );
    assert!(d[0] >= 19_990, "never early: min {}", d[0]);
    assert_eq!(stats.offered, N as u64);
    assert_eq!(stats.delivered, N as u64);
    (mean - 20_000.0).abs() <= 4_000.0 && within as f64 >= 0.95 * N as f64
}

#[test]
fn forward_loss_and_stats_match() {
    const N: usize = 5_000;
    const LEN: usize = 200;
    let sink = bind();
    let fwd = LinkConfig { loss: 0.10, delay_us: 5_000, seed: 12_345, ..LinkConfig::default() };
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), fwd, clean(5_000)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let rx = collect(sink, N, Duration::from_secs(10), stop.clone());
    let client = bind();
    for seq in 0..N as u32 {
        client.send_to(&packet(seq, LEN), relay.local_addr()).unwrap();
        if seq % 10 == 9 {
            thread::sleep(Duration::from_millis(1));
        }
    }
    // Wait until the relay has seen everything and its delivery horizon (5 ms) has passed.
    let deadline = Instant::now() + Duration::from_secs(3);
    while relay.stats().0.offered < N as u64 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(200));
    stop.store(true, Ordering::SeqCst);
    let got = rx.join().unwrap();
    let (fwd_stats, rev_stats) = relay.stats();
    relay.stop();

    let received = got.len() as u64;
    let loss = 1.0 - received as f64 / N as f64;
    println!(
        "relay 10% loss over {N} pkts: measured {:.2}% | stats offered {} delivered {} dropped_random {} received {}",
        loss * 100.0,
        fwd_stats.offered,
        fwd_stats.delivered,
        fwd_stats.dropped_random,
        received
    );
    assert_eq!(fwd_stats.offered, N as u64, "every datagram reached the relay");
    assert!((loss - 0.10).abs() <= 0.02, "loss {loss}");
    assert_eq!(fwd_stats.delivered, received);
    assert_eq!(fwd_stats.dropped_random, fwd_stats.offered - fwd_stats.delivered);
    assert_eq!(fwd_stats.bytes_offered, (N * LEN) as u64);
    assert_eq!(fwd_stats.bytes_delivered, received * LEN as u64);
    assert_eq!(rev_stats.offered, 0);
    // No duplicates.
    let mut seqs: Vec<u32> = got.iter().map(|g| g.0).collect();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len() as u64, received);
}

/// Upstream echo server; returns its address. Stops when `stop` is set.
fn echo_server(stop: Arc<AtomicBool>) -> (SocketAddr, thread::JoinHandle<Option<SocketAddr>>) {
    let s = bind();
    let a = addr(&s);
    let h = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut peer = None;
        while !stop.load(Ordering::SeqCst) {
            if let Ok((n, from)) = s.recv_from(&mut buf) {
                peer = Some(from);
                let _ = s.send_to(&buf[..n], from);
            }
        }
        peer
    });
    (a, h)
}

fn recv_payload(sock: &UdpSocket, max: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + max;
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        if let Ok(n) = sock.recv(&mut buf) {
            return Some(buf[..n].to_vec());
        }
    }
    None
}

#[test]
fn replies_go_to_most_recent_client() {
    let stop = Arc::new(AtomicBool::new(false));
    let (up, echo) = echo_server(stop.clone());
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), up, clean(1_000), clean(1_000)).unwrap();
    let a = bind();
    let b = bind();
    a.send_to(b"from-a", relay.local_addr()).unwrap();
    assert_eq!(recv_payload(&a, Duration::from_secs(1)).as_deref(), Some(&b"from-a"[..]));
    b.send_to(b"from-b", relay.local_addr()).unwrap();
    assert_eq!(recv_payload(&b, Duration::from_secs(1)).as_deref(), Some(&b"from-b"[..]));
    assert_eq!(recv_payload(&a, Duration::from_millis(100)), None, "a is no longer the client");
    let (f, r) = relay.stats();
    assert_eq!((f.offered, f.delivered, r.offered, r.delivered), (2, 2, 2, 2));
    relay.stop();
    stop.store(true, Ordering::SeqCst);
    let _ = echo.join();
}

#[test]
fn survives_connection_reset_from_dead_client() {
    // Client A talks, then disappears. The next reply to A triggers an ICMP port-unreachable,
    // which Windows reports as WSAECONNRESET on the relay's next recv_from. B must still work.
    let stop = Arc::new(AtomicBool::new(false));
    let (up, echo) = echo_server(stop.clone());
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), up, clean(1_000), clean(1_000)).unwrap();
    {
        let a = bind();
        a.send_to(b"a1", relay.local_addr()).unwrap();
        assert!(recv_payload(&a, Duration::from_secs(1)).is_some());
        a.send_to(b"a2", relay.local_addr()).unwrap();
        // Drop A before the echo of a2 comes back (1 ms + 1 ms of relay delay).
    }
    thread::sleep(Duration::from_millis(200));
    let b = bind();
    for i in 0..3u8 {
        b.send_to(&[b'b', i], relay.local_addr()).unwrap();
        assert_eq!(recv_payload(&b, Duration::from_secs(1)), Some(vec![b'b', i]), "round {i}");
    }
    relay.stop();
    stop.store(true, Ordering::SeqCst);
    let _ = echo.join();
}

#[test]
fn survives_connection_reset_from_dead_upstream() {
    // Pick a port, free it, and point the relay at it: forwarded packets bounce with ICMP and
    // the connected upstream socket sees WSAECONNRESET. Then bring the upstream up on that port.
    let probe = UdpSocket::bind(LOOPBACK_ANY).unwrap();
    let up = addr(&probe);
    drop(probe);
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), up, clean(1_000), clean(1_000)).unwrap();
    let client = bind();
    for _ in 0..5 {
        client.send_to(b"into-the-void", relay.local_addr()).unwrap();
    }
    thread::sleep(Duration::from_millis(200));
    let server = match UdpSocket::bind(up) {
        Ok(s) => s,
        Err(e) => {
            println!("could not rebind {up} ({e}); skipping second half");
            relay.stop();
            return;
        }
    };
    server.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    client.send_to(b"hello", relay.local_addr()).unwrap();
    let mut buf = [0u8; 64];
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut from = None;
    while Instant::now() < deadline && from.is_none() {
        if let Ok((n, f)) = server.recv_from(&mut buf) {
            if &buf[..n] == b"hello" {
                from = Some(f);
            }
        }
    }
    let from = from.expect("forward path alive after resets");
    server.send_to(b"reply", from).unwrap();
    assert_eq!(recv_payload(&client, Duration::from_secs(1)).as_deref(), Some(&b"reply"[..]), "reverse path alive");
    relay.stop();
}

#[test]
fn stop_returns_quickly_even_with_pending_packets() {
    let sink = bind();
    // 10 s delay: everything stays queued in the scheduler.
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), clean(10_000_000), clean(0)).unwrap();
    let client = bind();
    for seq in 0..100 {
        client.send_to(&packet(seq, 100), relay.local_addr()).unwrap();
    }
    thread::sleep(Duration::from_millis(50));
    let t = Instant::now();
    relay.stop();
    let busy = t.elapsed();

    let idle_relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), clean(0), clean(0)).unwrap();
    let t = Instant::now();
    idle_relay.stop();
    let idle = t.elapsed();

    let dropped_relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), clean(0), clean(0)).unwrap();
    let t = Instant::now();
    drop(dropped_relay);
    let dropped = t.elapsed();
    println!("stop(): with pending {busy:?}, idle {idle:?}, via Drop {dropped:?}");
    assert!(busy < Duration::from_secs(1));
    assert!(idle < Duration::from_secs(1));
    assert!(dropped < Duration::from_secs(1));
}

#[test]
fn outage_and_live_config() {
    let sink = bind();
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), clean(1_000), clean(1_000)).unwrap();
    let client = bind();
    let send_burst = |to: SocketAddr, n: u32| {
        for seq in 0..n {
            client.send_to(&packet(seq, 100), to).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
    };

    // Inside a (long) outage at 100% extra loss: everything dropped as Outage.
    relay.outage(5_000_000, 1.0);
    send_burst(relay.local_addr(), 20);
    let s = relay.stats().0;
    assert_eq!((s.offered, s.dropped_outage, s.delivered), (20, 20, 0));
    relay.stop();

    // After a short outage has ended: nothing dropped.
    let relay2 = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), clean(1_000), clean(1_000)).unwrap();
    relay2.outage(50_000, 1.0);
    thread::sleep(Duration::from_millis(150));
    send_burst(relay2.local_addr(), 20);
    let s2 = relay2.stats().0;
    assert_eq!((s2.offered, s2.dropped_outage, s2.delivered), (20, 0, 20), "outage over");

    // Live config: total random loss forward.
    relay2.set_config(LinkConfig { loss: 1.0, ..clean(1_000) }, clean(1_000));
    send_burst(relay2.local_addr(), 10);
    let s3 = relay2.stats().0;
    assert_eq!((s3.offered, s3.dropped_random, s3.delivered), (30, 10, 20));
    relay2.stop();
}

/// Precondition for the two reset tests: on Windows, a UDP socket that sent to a dead port gets
/// WSAECONNRESET (10054) from its next recv. (Informational elsewhere.)
#[test]
fn platform_reports_connection_reset() {
    let probe = UdpSocket::bind(LOOPBACK_ANY).unwrap();
    let dead = addr(&probe);
    drop(probe);
    let s = bind();
    s.send_to(b"x", dead).unwrap();
    thread::sleep(Duration::from_millis(50));
    let mut buf = [0u8; 16];
    let r = s.recv_from(&mut buf);
    println!("recv after send to dead port: {r:?}");
    if cfg!(windows) {
        let e = r.expect_err("expected an error");
        assert!(e.kind() == std::io::ErrorKind::ConnectionReset || e.raw_os_error() == Some(10054), "{e:?}");
    }
}

/// Paced sender: `pps` packets/s of `len` bytes for `secs`, timestamped. Returns packets sent.
fn paced_send(sock: &UdpSocket, to: SocketAddr, pps: f64, len: usize, secs: f64) -> u32 {
    let start = Instant::now();
    let mut sent = 0u32;
    loop {
        let el = start.elapsed().as_secs_f64();
        if el >= secs {
            return sent;
        }
        let target = (el * pps) as u32;
        while sent < target {
            let _ = sock.send_to(&packet(sent, len), to);
            sent += 1;
        }
        thread::sleep(Duration::from_micros(500));
    }
}

/// Sustained traffic over real sockets: below the bottleneck everything arrives on time; above
/// it the receive rate is pinned to the configured rate and the excess is drop-tail dropped.
#[test]
fn sustained_traffic_and_bottleneck_rate() {
    const LEN: usize = 1200;
    let link = LinkConfig { delay_us: 10_000, rate_bps: 20_000_000, ..LinkConfig::default() };

    // Phase 1: 15 Mbit/s into 20 Mbit/s for 1 s.
    let sink = bind();
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), link.clone(), clean(0)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let rx = collect(sink, usize::MAX, Duration::from_secs(5), stop.clone());
    let client = bind();
    let pps = 15e6 / (LEN as f64 * 8.0);
    let sent = paced_send(&client, relay.local_addr(), pps, LEN, 1.0);
    thread::sleep(Duration::from_millis(200));
    stop.store(true, Ordering::SeqCst);
    let got = rx.join().unwrap();
    let s = relay.stats().0;
    relay.stop();
    let mut d: Vec<u64> = got.iter().map(|g| g.1).collect();
    d.sort_unstable();
    println!(
        "15 Mbit/s through 20 Mbit/s relay: sent {sent}, relay offered {}, delivered {}, received {}, queue drops {}, delay p50 {:.2} p99 {:.2} max {:.2} ms",
        s.offered,
        s.delivered,
        got.len(),
        s.dropped_queue,
        percentile(&d, 0.5) as f64 / 1e3,
        percentile(&d, 0.99) as f64 / 1e3,
        d[d.len() - 1] as f64 / 1e3
    );
    assert_eq!(s.offered, sent as u64);
    assert_eq!(s.dropped_queue, 0);
    assert_eq!(got.len() as u64, s.delivered);

    // Phase 2: 30 Mbit/s into 20 Mbit/s for 1.5 s; measure arrival rate after the queue fills.
    let sink = bind();
    let relay = Relay::spawn(LOOPBACK_ANY.parse().unwrap(), addr(&sink), link, clean(0)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let rx = thread::spawn({
        let stop = stop.clone();
        move || {
            let mut arrivals = Vec::new();
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(5);
            while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                if let Ok(n) = sink.recv(&mut buf) {
                    arrivals.push((now_us(), n));
                }
            }
            arrivals
        }
    });
    let pps = 30e6 / (LEN as f64 * 8.0);
    let sent = paced_send(&client, relay.local_addr(), pps, LEN, 1.5);
    thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    let arrivals = rx.join().unwrap();
    let s = relay.stats().0;
    relay.stop();
    // Window from 0.5 s to 1.4 s after the first arrival (queue full, sender still active).
    let t0 = arrivals.first().map(|a| a.0).unwrap_or(0);
    let (lo, hi) = (t0 + 500_000, t0 + 1_400_000);
    let bytes: usize = arrivals.iter().filter(|a| a.0 >= lo && a.0 < hi).map(|a| a.1).sum();
    let mbit = bytes as f64 * 8.0 / 0.9 / 1e6;
    println!(
        "30 Mbit/s into 20 Mbit/s relay: sent {sent}, offered {}, delivered {}, queue drops {}, measured rate {:.2} Mbit/s",
        s.offered, s.delivered, s.dropped_queue, mbit
    );
    assert!(s.dropped_queue > 0);
    assert!((mbit - 20.0).abs() <= 1.0, "rate {mbit}");
}
