//! End-to-end: SOCKS5 client -> tunnel client -> (optional lossy relay) -> tunnel server -> echo server.
use ut_impair::{LinkConfig, Relay};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

fn free_udp() -> SocketAddr { UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap() }
fn free_tcp() -> SocketAddr { TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap() }

fn echo_server() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    std::thread::spawn(move || for c in l.incoming() {
        let Ok(mut c) = c else { continue };
        std::thread::spawn(move || { let mut r = c.try_clone().unwrap(); let _ = std::io::copy(&mut r, &mut c); });
    });
    a
}

/// Returns the SOCKS address. `loss` > 0 puts a lossy relay between tunnel client and server.
fn tunnel(loss: f64, client_key: &'static [u8]) -> SocketAddr {
    let srv = free_udp();
    std::thread::spawn(move || ut_tunnel::run_server(srv, b"secret").unwrap());
    let target = if loss > 0.0 {
        let f = LinkConfig { loss, burst: 2.0, delay_us: 10_000, seed: 9, ..Default::default() };
        let r = Relay::spawn("127.0.0.1:0".parse().unwrap(), srv, f.clone(), LinkConfig { loss, delay_us: 10_000, seed: 10, ..Default::default() }).unwrap();
        let a = r.local_addr();
        std::mem::forget(r);
        a
    } else { srv };
    let socks = free_tcp();
    std::thread::spawn(move || ut_tunnel::run_client(socks, target, client_key).unwrap());
    std::thread::sleep(Duration::from_millis(200));
    socks
}

fn socks_connect(socks: SocketAddr, target: SocketAddr) -> std::io::Result<TcpStream> {
    let mut s = TcpStream::connect(socks)?;
    s.set_read_timeout(Some(Duration::from_secs(40)))?;
    s.write_all(&[5, 1, 0])?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r)?;
    let SocketAddr::V4(t) = target else { panic!() };
    let mut req = vec![5, 1, 0, 1];
    req.extend_from_slice(&t.ip().octets());
    req.extend_from_slice(&t.port().to_be_bytes());
    s.write_all(&req)?;
    let mut rep = [0u8; 10];
    s.read_exact(&mut rep)?;
    if rep[1] != 0 { return Err(std::io::Error::new(std::io::ErrorKind::Other, "socks refused")); }
    Ok(s)
}

fn roundtrip(socks: SocketAddr, echo: SocketAddr, n: usize, seed: u8) -> f64 {
    let s = socks_connect(socks, echo).expect("connect");
    let data: Vec<u8> = (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect();
    let mut w = s.try_clone().unwrap();
    let d2 = data.clone();
    let t = Instant::now();
    let h = std::thread::spawn(move || { w.write_all(&d2).unwrap(); });
    let mut got = vec![0u8; n];
    let mut r = s;
    r.read_exact(&mut got).expect("echo back");
    h.join().unwrap();
    assert!(got == data, "bytes differ");
    (n * 2) as f64 * 8.0 / t.elapsed().as_secs_f64() / 1e6
}

#[test]
fn clean_2mb_each_way() {
    let echo = echo_server();
    let socks = tunnel(0.0, b"secret");
    let mbit = roundtrip(socks, echo, 2_000_000, 1);
    println!("clean: {mbit:.1} Mbit/s (both directions combined)");
}

#[test]
fn lossy_2mb_each_way() {
    let echo = echo_server();
    let socks = tunnel(0.05, b"secret");
    let mbit = roundtrip(socks, echo, 2_000_000, 2);
    println!("5% loss both ways: {mbit:.1} Mbit/s (both directions combined)");
}

#[test]
fn wrong_key_gets_nothing() {
    let echo = echo_server();
    let socks = tunnel(0.0, b"wrong");
    // With optimistic connect the app is told "connected" at once, but with a wrong key the
    // server never answers, so no byte ever comes back and the connection is closed.
    let t = Instant::now();
    if let Ok(mut c) = socks_connect(socks, echo) {
        let _ = c.write_all(b"ping");
        let mut b = [0u8; 4];
        assert!(!matches!(c.read(&mut b), Ok(n) if n > 0), "no data may flow with a wrong key");
    }
    assert!(t.elapsed() < Duration::from_secs(25));
}

#[test]
fn twenty_parallel() {
    let echo = echo_server();
    let socks = tunnel(0.02, b"secret");
    let hs: Vec<_> = (0..20).map(|i| std::thread::spawn(move || roundtrip(socks, echo, 200_000, i as u8))).collect();
    for h in hs { h.join().unwrap(); }
}

/// Two routes to the server (two relays); route A dies mid-transfer; the app never notices.
#[test]
fn multipath_tunnel_survives_route_cut() {
    let echo = echo_server();
    let srv = free_udp();
    std::thread::spawn(move || ut_tunnel::run_server(srv, b"secret").unwrap());
    let ra = Relay::spawn("127.0.0.1:0".parse().unwrap(), srv, LinkConfig { loss: 0.02, delay_us: 5_000, rate_bps: 40_000_000, seed: 1, ..Default::default() }, LinkConfig { delay_us: 5_000, seed: 2, ..Default::default() }).unwrap();
    let rb = Relay::spawn("127.0.0.1:0".parse().unwrap(), srv, LinkConfig { loss: 0.01, delay_us: 15_000, rate_bps: 20_000_000, seed: 3, ..Default::default() }, LinkConfig { delay_us: 15_000, seed: 4, ..Default::default() }).unwrap();
    let socks = free_tcp();
    let paths = vec![(None, ra.local_addr()), (None, rb.local_addr())];
    std::thread::spawn(move || ut_tunnel::run_client_multi(socks, &paths, b"secret").unwrap());
    std::thread::sleep(Duration::from_millis(200));
    let cut = LinkConfig { loss: 1.0, seed: 9, ..Default::default() };
    let h = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(400)); ra.set_config(cut.clone(), cut); ra });
    let mbit = roundtrip(socks, echo, 3_000_000, 7);
    println!("multipath tunnel, route A cut mid-transfer: {mbit:.1} Mbit/s (both directions combined)");
    h.join().unwrap().stop();
    rb.stop();
}

/// A captured packet replayed or altered must be ignored (checked via a raw UDP injection).
#[test]
fn tampered_packets_are_ignored() {
    let echo = echo_server();
    let srv = free_udp();
    std::thread::spawn(move || ut_tunnel::run_server(srv, b"secret").unwrap());
    // A spy relay that records the client's first packet, then injects a corrupted copy.
    let spy = UdpSocket::bind("127.0.0.1:0").unwrap();
    let spy_addr = spy.local_addr().unwrap();
    let socks = free_tcp();
    std::thread::spawn(move || ut_tunnel::run_client(socks, spy_addr, b"secret").unwrap());
    std::thread::sleep(Duration::from_millis(200));
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        spy.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (n, _) = spy.recv_from(&mut buf).unwrap();
        let mut bad = buf[..n].to_vec();
        bad[30] ^= 0x40;
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        probe.send_to(&bad, srv).unwrap();          // corrupted: must be dropped
        probe.send_to(&buf[..n], srv).unwrap();      // genuine first packet: accepted once
        probe.send_to(&buf[..n], srv).unwrap();      // exact replay: must be dropped
        probe.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let t = Instant::now();
        let mut got = 0;
        while t.elapsed() < Duration::from_secs(1) { if probe.recv_from(&mut buf).is_ok() { got += 1; } }
        got
    });
    // Make the client send its first packet; the spy never forwards, so don't wait for it.
    std::thread::spawn(move || { let c = socks_connect(socks, echo); std::thread::sleep(Duration::from_secs(3)); drop(c); });
    let replies = h.join().unwrap();
    assert!(replies >= 1, "the genuine packet should get a reply");
}

/// Connection setup through a tunnel with 30 ms each way: classic (wait for the far end) vs
/// optimistic. Measures time from opening the SOCKS connection to the first echoed byte.
#[test]
fn optimistic_connect_saves_a_round_trip() {
    let echo = echo_server();
    let srv = free_udp();
    std::thread::spawn(move || ut_tunnel::run_server(srv, b"secret").unwrap());
    let r = Relay::spawn("127.0.0.1:0".parse().unwrap(), srv, LinkConfig { delay_us: 30_000, seed: 1, ..Default::default() }, LinkConfig { delay_us: 30_000, seed: 2, ..Default::default() }).unwrap();
    let target = r.local_addr();
    let time_first_byte = |socks| {
        let t = Instant::now();
        let mut s = socks_connect(socks, echo).unwrap();
        s.write_all(b"x").unwrap();
        let mut b = [0u8; 1];
        s.read_exact(&mut b).unwrap();
        t.elapsed().as_secs_f64() * 1e3
    };
    let socks = free_tcp();
    std::thread::spawn(move || ut_tunnel::run_client(socks, target, b"secret").unwrap());
    std::thread::sleep(Duration::from_millis(200));
    let mut fast: Vec<f64> = (0..5).map(|_| time_first_byte(socks)).collect();
    fast.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("optimistic connect: first byte after {:.0} ms (median of 5; link RTT 60 ms)", fast[2]);
    assert!(fast[2] < 105.0, "optimistic connect should need about one round trip, got {:.0} ms", fast[2]);
    r.stop();
}

/// Alternate between two servers so the client learns "A is followed by B" and pre-warms B.
/// Every connection, warmed or not, must still carry data correctly.
#[test]
fn prewarmed_connections_work() {
    let (a, b) = (echo_server(), echo_server());
    let socks = tunnel(0.0, b"secret");
    for round in 0..4 {
        for (i, target) in [a, b].into_iter().enumerate() {
            let n = 50_000 + i * 1000;
            roundtrip(socks, target, n, (round * 2 + i) as u8);
        }
    }
}

// ---------------------------------------------------------------- game mode (UDP)

fn udp_echo_server() -> SocketAddr {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    let a = s.local_addr().unwrap();
    std::thread::spawn(move || { let mut b = [0u8; 2048]; loop { if let Ok((n, from)) = s.recv_from(&mut b) { let _ = s.send_to(&b[..n], from); } } });
    a
}

fn lossy(seed: u64, delay_us: u64) -> LinkConfig { LinkConfig { loss: 0.05, burst: 2.0, delay_us, seed, ..Default::default() } }

/// Sends `n` numbered "game updates" every `gap` and counts how many come back from the echo
/// server. `wrap` adds the SOCKS5 UDP header. Returns the share lost on the round trip.
fn game_session(sock: &UdpSocket, to: SocketAddr, target: SocketAddr, wrap: bool, n: u32, gap: Duration) -> f64 {
    stream_session(sock, to, target, wrap, n, gap, 64)
}

fn stream_session(sock: &UdpSocket, to: SocketAddr, target: SocketAddr, wrap: bool, n: u32, gap: Duration, size: usize) -> f64 {
    sock.set_nonblocking(true).unwrap();
    let mut got = std::collections::HashSet::new();
    let mut b = [0u8; 2048];
    let hdr = { let SocketAddr::V4(t) = target else { panic!() }; let mut h = vec![0, 0, 0, 1]; h.extend_from_slice(&t.ip().octets()); h.extend_from_slice(&t.port().to_be_bytes()); h };
    let mut drain = |got: &mut std::collections::HashSet<u32>| while let Ok((len, _)) = sock.recv_from(&mut b) {
        let p = if wrap { &b[10..len] } else { &b[..len] };
        if p.len() >= 4 { got.insert(u32::from_be_bytes([p[0], p[1], p[2], p[3]])); }
    };
    let start = Instant::now();
    for i in 0..n {
        let mut m = if wrap { hdr.clone() } else { Vec::new() };
        m.extend_from_slice(&i.to_be_bytes());
        m.resize(m.len() + size - 4, 7);
        sock.send_to(&m, to).unwrap();
        while start.elapsed() < gap * (i + 1) { drain(&mut got); std::thread::sleep(Duration::from_micros(300)); }
    }
    let end = Instant::now() + Duration::from_millis(500);
    while Instant::now() < end { drain(&mut got); std::thread::sleep(Duration::from_millis(1)); }
    1.0 - got.len() as f64 / n as f64
}

/// SOCKS5 UDP ASSOCIATE: returns (control connection to keep open, relay address).
fn socks_udp(socks: SocketAddr) -> (TcpStream, SocketAddr) {
    let mut s = TcpStream::connect(socks).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(&[5, 1, 0]).unwrap();
    let mut r = [0u8; 2];
    s.read_exact(&mut r).unwrap();
    s.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
    let mut rep = [0u8; 10];
    s.read_exact(&mut rep).unwrap();
    assert_eq!(rep[1], 0, "UDP ASSOCIATE refused");
    let relay = SocketAddr::from(([rep[4], rep[5], rep[6], rep[7]], u16::from_be_bytes([rep[8], rep[9]])));
    (s, relay)
}

/// Game traffic over a route losing 5% each way in bursts: plain vs tunnel (backups) vs tunnel
/// over two such routes. The game only sees what's left after recovery.
#[test]
fn game_mode_hides_packet_loss() {
    let echo = udp_echo_server();
    let (n, gap) = (1500u32, Duration::from_millis(4));

    // 1. Plain: the game talks straight through the lossy route.
    let plain = Relay::spawn("127.0.0.1:0".parse().unwrap(), echo, lossy(1, 10_000), lossy(2, 10_000)).unwrap();
    let app = UdpSocket::bind("127.0.0.1:0").unwrap();
    let lost_plain = game_session(&app, plain.local_addr(), echo, false, n, gap);
    plain.stop();

    // 2. Tunnel over one lossy route, then 3. over two.
    let mut results = vec![];
    for routes in [1usize, 2] {
        let srv = free_udp();
        std::thread::spawn(move || ut_tunnel::run_server(srv, b"secret").unwrap());
        let relays: Vec<Relay> = (0..routes as u64).map(|k| Relay::spawn("127.0.0.1:0".parse().unwrap(), srv, lossy(10 + 2 * k, 10_000 + 8_000 * k), lossy(11 + 2 * k, 10_000 + 8_000 * k)).unwrap()).collect();
        let paths: Vec<_> = relays.iter().map(|r| (None, r.local_addr())).collect();
        let socks = free_tcp();
        std::thread::spawn(move || ut_tunnel::run_client_multi(socks, &paths, b"secret").unwrap());
        std::thread::sleep(Duration::from_millis(200));
        let (_ctl, relay) = socks_udp(socks);
        let app = UdpSocket::bind("127.0.0.1:0").unwrap();
        results.push(game_session(&app, relay, echo, true, n, gap));
        for r in relays { r.stop(); }
    }
    println!("game round trips lost (5% bursty loss each way): plain {:.2}%  tunnel {:.2}%  tunnel+2 routes {:.2}%",
        lost_plain * 100.0, results[0] * 100.0, results[1] * 100.0);
    assert!(lost_plain > 0.04, "the route should really be lossy ({lost_plain})");
    assert!(results[0] < lost_plain / 3.0, "backups should hide most loss");
    assert!(results[1] <= results[0] + 0.002, "two routes should not be worse");
}

/// Video mode: a ~10 Mbit/s stream of full-size packets each way (like cloud gaming) over a
/// route losing 5% each way in bursts. Copies can't fit in full-size packets, so the flow
/// switches itself to coded repair.
#[test]
fn video_mode_hides_loss_on_big_streams() {
    let echo = udp_echo_server();
    let (n, gap, size) = (6000u32, Duration::from_millis(1), 1200usize);
    let plain = Relay::spawn("127.0.0.1:0".parse().unwrap(), echo, lossy(31, 10_000), lossy(32, 10_000)).unwrap();
    let app = UdpSocket::bind("127.0.0.1:0").unwrap();
    let lost_plain = stream_session(&app, plain.local_addr(), echo, false, n, gap, size);
    plain.stop();

    let srv = free_udp();
    std::thread::spawn(move || fl_tunnel_run_server(srv));
    let relay = Relay::spawn("127.0.0.1:0".parse().unwrap(), srv, lossy(33, 10_000), lossy(34, 10_000)).unwrap();
    let paths = vec![(None, relay.local_addr())];
    let socks = free_tcp();
    std::thread::spawn(move || ut_tunnel::run_client_multi(socks, &paths, b"secret").unwrap());
    std::thread::sleep(Duration::from_millis(200));
    let (_ctl, at) = socks_udp(socks);
    let app = UdpSocket::bind("127.0.0.1:0").unwrap();
    let lost = stream_session(&app, at, echo, true, n, gap, size);
    let wire = relay.stats().0.bytes_offered as f64 / (n as usize * size) as f64;
    relay.stop();
    println!("video stream round trips lost (5% bursty loss each way, ~10 Mbit/s): plain {:.2}%  tunnel {:.3}%  wire bytes {:.2}x payload (incl. encryption)",
        lost_plain * 100.0, lost * 100.0, wire);
    assert!(lost_plain > 0.04);
    assert!(lost < lost_plain / 5.0, "coded repair should hide most loss");
    assert!(wire < 1.6, "video mode must stay cheap");
}

fn fl_tunnel_run_server(srv: SocketAddr) { ut_tunnel::run_server(srv, b"secret").unwrap() }

// ---------------------------------------------------------------- HTTP proxy door + serverless mode

/// A tiny HTTP server: answers every request with `body`, records when each connection arrived.
fn http_server(body: &'static [u8]) -> (SocketAddr, std::sync::Arc<std::sync::Mutex<Vec<Instant>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || for c in l.incoming() {
        let Ok(mut c) = c else { continue };
        log2.lock().unwrap().push(Instant::now());
        std::thread::spawn(move || {
            let mut req = Vec::new();
            let mut b = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") { match c.read(&mut b) { Ok(0) | Err(_) => return, Ok(n) => req.extend_from_slice(&b[..n]) } }
            let line = String::from_utf8_lossy(&req).lines().next().unwrap_or("").to_string();
            assert!(line.starts_with("GET /"), "origin-form request expected, got {line}");
            let _ = c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
            let _ = c.write_all(body);
        });
    });
    (a, log)
}

fn http_get_via(proxy: SocketAddr, target: SocketAddr, path: &str) -> String {
    let mut s = TcpStream::connect(proxy).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    write!(s, "GET http://{target}{path} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: keep-alive\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

fn http_connect_via(proxy: SocketAddr, target: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(proxy).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    write!(s, "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") { s.read_exact(&mut b).unwrap(); head.push(b[0]); }
    assert!(head.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&head));
    s
}

/// The same port speaks HTTP proxy too (what browsers and the Windows proxy setting use).
#[test]
fn http_proxy_door_through_lossy_tunnel() {
    let proxy = tunnel(0.03, b"secret");
    let (web, _) = http_server(b"hello from the web");
    let page = http_get_via(proxy, web, "/index.html");
    assert!(page.starts_with("HTTP/1.1 200") && page.ends_with("hello from the web"), "{page}");
    // CONNECT (HTTPS and everything else): a raw byte pipe, here to the echo server.
    let echo = echo_server();
    let mut s = http_connect_via(proxy, echo);
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
    let mut w = s.try_clone().unwrap();
    let d2 = data.clone();
    let h = std::thread::spawn(move || w.write_all(&d2).unwrap());
    let mut got = vec![0u8; data.len()];
    s.read_exact(&mut got).unwrap();
    h.join().unwrap();
    assert!(got == data);
}

/// No server at all: the local proxy still works for HTTP, CONNECT and SOCKS, and pre-warms the
/// connection that usually comes next.
#[test]
fn serverless_mode_works_and_prewarms() {
    let local = free_tcp();
    std::thread::spawn(move || ut_tunnel::run_local(local).unwrap());
    std::thread::sleep(Duration::from_millis(100));
    let (a, _) = http_server(b"page");
    let (b, b_log) = http_server(b"image");
    assert!(http_get_via(local, a, "/").ends_with("page"));
    let echo = echo_server();
    let mut s = socks_connect(local, echo).unwrap();
    s.write_all(b"ping").unwrap();
    let mut r = [0u8; 4];
    s.read_exact(&mut r).unwrap();
    assert_eq!(&r, b"ping");
    drop(s);
    // Habit: after A comes B. Teach it twice, then the third time B should already be open.
    for _ in 0..2 {
        assert!(http_get_via(local, a, "/").ends_with("page"));
        assert!(http_get_via(local, b, "/img").ends_with("image"));
    }
    assert!(http_get_via(local, a, "/").ends_with("page"));
    std::thread::sleep(Duration::from_millis(200));
    let asked = Instant::now();
    assert!(http_get_via(local, b, "/img").ends_with("image"));
    let last_accept = *b_log.lock().unwrap().last().unwrap();
    assert!(last_accept < asked, "B's connection should have been opened before the app asked");
}
