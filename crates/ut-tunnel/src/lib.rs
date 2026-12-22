//! ut-tunnel: a SOCKS5 tunnel whose traffic travels as fountain streams over UDP.
//!
//! Run `run_server` on a machine on the far side of a bad link, and `run_client` on this one;
//! then point any app at the client's SOCKS5 address. Each TCP connection is carried as coded
//! fountain streams, so losses on the link are repaired with fresh equations instead of resends.
//! Every packet is encrypted and authenticated with ChaCha20-Poly1305 under a per-session key
//! derived from the shared secret, with replay protection (see `engine`). A client may use
//! several network paths (adapters) at once: `run_client_multi`.
pub mod aead;
pub mod auth;
pub mod game;
mod engine;
pub mod dns;
pub mod local;
pub mod race;
pub mod shield;
pub use local::{run_local, run_local_on, run_local_unpredicted, Hub};

use engine::{AppEv, Cmd, Engine, MAX_QUEUED};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Copy a TCP stream into the pump, with backpressure.
fn pump_reader(mut tcp: TcpStream, sess: u64, base: u16, cmds: mpsc::Sender<Cmd>, queued: Arc<AtomicUsize>) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        while queued.load(Ordering::Relaxed) > MAX_QUEUED { std::thread::sleep(Duration::from_millis(2)); }
        match tcp.read(&mut buf) {
            Ok(0) | Err(_) => { let _ = cmds.send(Cmd::Eof { sess, base }); return; }
            Ok(n) => {
                queued.fetch_add(n, Ordering::Relaxed);
                if cmds.send(Cmd::Data { sess, base, bytes: buf[..n].to_vec() }).is_err() { return; }
            }
        }
    }
}

/// Copy pump output into a TCP stream until end of stream.
fn pump_writer(mut tcp: TcpStream, rx: mpsc::Receiver<AppEv>) {
    while let Ok(ev) = rx.recv() {
        match ev {
            AppEv::Data(d) => { if tcp.write_all(&d).is_err() { break; } }
            AppEv::Eof => break,
        }
    }
    let _ = tcp.shutdown(Shutdown::Write);
}

/// What a SOCKS5 client asked for.
enum SocksReq { Connect(String), Udp }

/// Minimal SOCKS5 handshake (no auth, CONNECT). Returns the target as "host:port".
#[allow(dead_code)]
fn socks5_handshake(tcp: &mut TcpStream) -> io::Result<String> {
    match socks5_request(tcp)? {
        SocksReq::Connect(t) => Ok(t),
        SocksReq::Udp => Err(io::Error::new(io::ErrorKind::InvalidData, "UDP not expected here")),
    }
}

/// SOCKS5 handshake (no auth): CONNECT (TCP) or UDP ASSOCIATE (game mode).
fn socks5_request(tcp: &mut TcpStream) -> io::Result<SocksReq> {
    let mut h = [0u8; 2];
    tcp.read_exact(&mut h)?;
    if h[0] != 5 { return Err(io::Error::new(io::ErrorKind::InvalidData, "not SOCKS5")); }
    let mut methods = vec![0u8; h[1] as usize];
    tcp.read_exact(&mut methods)?;
    if !methods.contains(&0) { tcp.write_all(&[5, 0xff])?; return Err(io::Error::new(io::ErrorKind::InvalidData, "no acceptable auth")); }
    tcp.write_all(&[5, 0])?;
    let mut req = [0u8; 4];
    tcp.read_exact(&mut req)?;
    if req[1] != 1 && req[1] != 3 {
        tcp.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0])?; // command not supported
        return Err(io::Error::new(io::ErrorKind::InvalidData, "only CONNECT and UDP ASSOCIATE are supported"));
    }
    let udp = req[1] == 3;
    let host = match req[3] {
        1 => { let mut a = [0u8; 4]; tcp.read_exact(&mut a)?; std::net::Ipv4Addr::from(a).to_string() }
        3 => { let mut l = [0u8; 1]; tcp.read_exact(&mut l)?; let mut d = vec![0u8; l[0] as usize]; tcp.read_exact(&mut d)?; String::from_utf8_lossy(&d).to_string() }
        4 => { let mut a = [0u8; 16]; tcp.read_exact(&mut a)?; format!("[{}]", std::net::Ipv6Addr::from(a)) }
        _ => { tcp.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0])?; return Err(io::Error::new(io::ErrorKind::InvalidData, "bad address type")); }
    };
    let mut p = [0u8; 2];
    tcp.read_exact(&mut p)?;
    if udp { return Ok(SocksReq::Udp); }
    Ok(SocksReq::Connect(format!("{host}:{}", u16::from_be_bytes(p))))
}

/// How an app asked for a connection: the proxy front door speaks SOCKS5 and HTTP on one port,
/// so apps with either setting (and the Windows system proxy, which is HTTP) all get in.
pub(crate) enum Door { Socks, HttpConnect, HttpPlain }

/// One request at the front door.
pub(crate) enum ProxyReq {
    /// Open a TCP connection to `target`; `early` is data the app already sent (plain HTTP:
    /// the rewritten request head and any body bytes read with it).
    Connect { target: String, door: Door, early: Vec<u8> },
    Udp,
}

impl Door {
    /// What to tell the app once its connection is (or is assumed) open, or failed.
    pub(crate) fn reply(&self, ok: bool) -> &'static [u8] {
        match (self, ok) {
            (Door::Socks, true) => &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
            (Door::Socks, false) => &[5, 5, 0, 1, 0, 0, 0, 0, 0, 0],
            (Door::HttpConnect, true) => b"HTTP/1.1 200 Connection established\r\n\r\n",
            (_, false) => b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            (Door::HttpPlain, true) => b"",
        }
    }
}

/// Read one request at the front door: SOCKS5 if the first byte is 5, otherwise HTTP proxy
/// (`CONNECT host:port` for HTTPS and anything else, or `GET http://host/path` for plain HTTP).
pub(crate) fn proxy_request(tcp: &mut TcpStream) -> io::Result<ProxyReq> {
    let mut first = [0u8; 1];
    if tcp.peek(&mut first)? == 0 { return Err(io::ErrorKind::UnexpectedEof.into()); }
    if first[0] == 5 {
        return Ok(match socks5_request(tcp)? { SocksReq::Connect(target) => ProxyReq::Connect { target, door: Door::Socks, early: Vec::new() }, SocksReq::Udp => ProxyReq::Udp });
    }
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break i + 4; }
        if buf.len() > 64 * 1024 { return Err(bad("request head too large")); }
        let n = tcp.read(&mut chunk)?;
        if n == 0 { return Err(io::ErrorKind::UnexpectedEof.into()); }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let line = lines.next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (method, uri, version) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or("HTTP/1.1"));
    if method.eq_ignore_ascii_case("CONNECT") {
        if !uri.contains(':') { return Err(bad("CONNECT needs host:port")); }
        return Ok(ProxyReq::Connect { target: uri.to_string(), door: Door::HttpConnect, early: buf[head_end..].to_vec() });
    }
    // Plain HTTP: absolute URI -> origin form, one request per connection.
    let rest = uri.strip_prefix("http://").ok_or_else(|| { let _ = tcp.write_all(Door::HttpPlain.reply(false)); bad("only http:// URIs or CONNECT") })?;
    let (hostport, path) = match rest.find('/') { Some(i) => (&rest[..i], &rest[i..]), None => (rest, "/") };
    let target = if hostport.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) && !hostport.ends_with(']') { hostport.to_string() } else { format!("{hostport}:80") };
    let mut out = format!("{method} {path} {version}\r\n");
    for h in lines.filter(|h| !h.is_empty()) {
        let name = h.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        if matches!(name.as_str(), "connection" | "proxy-connection" | "keep-alive" | "proxy-authorization") { continue; }
        out.push_str(h);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut early = out.into_bytes();
    early.extend_from_slice(&buf[head_end..]);
    Ok(ProxyReq::Connect { target, door: Door::HttpPlain, early })
}

/// SOCKS5 server on `listen`; every connection is tunnelled to `server` as fountain streams.
/// Blocks forever.
pub fn run_client(listen: SocketAddr, server: SocketAddr, key: &[u8]) -> io::Result<()> {
    run_client_multi(listen, &[(None, server)], key)
}

/// Like [`run_client`], over several paths at once: each `(local_ip, server)` pair is one path,
/// e.g. the same server reached through the Wi-Fi adapter and through a phone tether. Packets
/// are spread over the paths by measured speed; a path that dies only removes capacity.
pub fn run_client_multi(listen: SocketAddr, paths: &[(Option<std::net::IpAddr>, SocketAddr)], key: &[u8]) -> io::Result<()> {
    let listener = TcpListener::bind(listen)?;
    let mut socks = Vec::new();
    for &(local, server) in paths {
        let bind: SocketAddr = match local { Some(ip) => SocketAddr::new(ip, 0), None => if server.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() } };
        socks.push((UdpSocket::bind(bind)?, server));
    }
    let session = u64::from_be_bytes(auth::sha256(&[ut_core::clock::now_us().to_be_bytes(), (std::process::id() as u64).to_be_bytes(), (listener.local_addr()?.port() as u64).to_be_bytes()].concat())[..8].try_into().unwrap());
    let (ctx, crx) = mpsc::channel();
    let engine = Engine::client(socks, key, session, crx)?;
    std::thread::spawn(move || engine.run());
    let next = Arc::new(AtomicU16::new(0));
    let habits = Arc::new(Mutex::new(Habits::default()));
    let flows = Arc::new(AtomicU16::new(1));
    for conn in listener.incoming() {
        let Ok(mut tcp) = conn else { continue };
        let ctx = ctx.clone();
        let next = next.clone();
        let habits = habits.clone();
        let flows = flows.clone();
        std::thread::spawn(move || {
            let _ = tcp.set_nodelay(true);
            let (target, door, early) = match proxy_request(&mut tcp) {
                Ok(ProxyReq::Connect { target, door, early }) => (target, door, early),
                Ok(ProxyReq::Udp) => { game_association(tcp, &ctx, &flows); return; }
                Err(_) => return,
            };
            // Already there before you ask: warm up the connections this one usually leads to.
            let predicted = habits.lock().map(|mut h| h.on_open(&target, ut_core::clock::now_us())).unwrap_or_default();
            for p in predicted { warm(&ctx, &next, session, p); }
            let base = next.fetch_add(2, Ordering::Relaxed) & !1;
            let (atx, arx) = mpsc::channel();
            let queued = Arc::new(AtomicUsize::new(0));
            if ctx.send(Cmd::Open { base, first: target.into_bytes(), to_app: atx, queued: queued.clone() }).is_err() { return; }
            if !early.is_empty() && ctx.send(Cmd::Data { sess: session, base, bytes: early }).is_err() { return; }
            // Optimistic connect: tell the app it is connected right away instead of waiting a
            // round trip for the far end. Its first bytes are buffered at the server until the
            // target answers; if the target fails, the connection is closed.
            // (UNDERTOW_NO_OPTIMISTIC=1 restores the classic wait, for comparisons.)
            if std::env::var_os("UNDERTOW_NO_OPTIMISTIC").is_some() {
                let ok = matches!(arx.recv_timeout(Duration::from_secs(15)), Ok(AppEv::Data(d)) if d == b"OK");
                if tcp.write_all(door.reply(ok)).is_err() || !ok { let _ = ctx.send(Cmd::Eof { sess: session, base }); return; }
                let Ok(rd) = tcp.try_clone() else { return };
                std::thread::spawn(move || pump_reader(rd, session, base, ctx, queued));
                pump_writer(tcp, arx);
                return;
            }
            if tcp.write_all(door.reply(true)).is_err() { let _ = ctx.send(Cmd::Eof { sess: session, base }); return; }
            let Ok(rd) = tcp.try_clone() else { return };
            std::thread::spawn(move || pump_reader(rd, session, base, ctx, queued));
            match arx.recv_timeout(Duration::from_secs(15)) {
                Ok(AppEv::Data(d)) if d == b"OK" => pump_writer(tcp, arx),
                _ => { let _ = tcp.shutdown(Shutdown::Both); }
            }
        });
    }
    Ok(())
}

/// Game mode (SOCKS5 UDP ASSOCIATE): open a local relay port for the app's datagrams, hand it to
/// the engine, and keep the association until the app closes its control connection.
fn game_association(mut tcp: TcpStream, ctx: &mpsc::Sender<Cmd>, flows: &AtomicU16) {
    let ip = tcp.local_addr().map(|a| a.ip()).unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let Ok(relay) = UdpSocket::bind(SocketAddr::new(ip, 0)) else { let _ = tcp.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]); return };
    let Ok(at) = relay.local_addr() else { return };
    let mut reply = vec![5, 0, 0];
    reply.extend_from_slice(&game::addr_bytes(at));
    if tcp.write_all(&reply).is_err() { return; }
    let flow = flows.fetch_add(1, Ordering::Relaxed);
    if ctx.send(Cmd::Associate { flow, sock: relay }).is_err() { return; }
    let mut b = [0u8; 64];
    while matches!(tcp.read(&mut b), Ok(n) if n > 0) {}
    let _ = ctx.send(Cmd::Dissociate { flow });
}

/// Learns which connection usually follows which ("after A, this person opens B within 10 s").
#[derive(Default)]
struct Habits { next: HashMap<String, HashMap<String, u32>>, last: Option<(String, u64)> }

impl Habits {
    /// Record an open and return up to 2 targets worth warming up.
    fn on_open(&mut self, target: &str, now: u64) -> Vec<String> {
        if let Some((prev, t)) = self.last.take() {
            if prev != target && now.saturating_sub(t) < 10_000_000 {
                *self.next.entry(prev).or_default().entry(target.to_string()).or_insert(0) += 1;
            }
        }
        self.last = Some((target.to_string(), now));
        if self.next.len() > 10_000 { self.next.clear(); }
        let Some(succ) = self.next.get(target) else { return vec![] };
        let total: u32 = succ.values().sum();
        let mut c: Vec<(&String, &u32)> = succ.iter().filter(|(_, &n)| n >= 2 && n * 10 >= total * 3).collect();
        c.sort_by(|a, b| b.1.cmp(a.1));
        c.into_iter().take(2).map(|(t, _)| t.clone()).collect()
    }
}

/// Ask the server to open `target` in advance and keep it ready for a few seconds.
fn warm(ctx: &mpsc::Sender<Cmd>, next: &AtomicU16, session: u64, target: String) {
    let base = next.fetch_add(2, Ordering::Relaxed) & !1;
    let (atx, arx) = mpsc::channel();
    if ctx.send(Cmd::Open { base, first: format!("?{target}").into_bytes(), to_app: atx, queued: Arc::new(AtomicUsize::new(0)) }).is_err() { return; }
    let ctx = ctx.clone();
    std::thread::spawn(move || { let _ = arx.recv_timeout(Duration::from_secs(5)); let _ = ctx.send(Cmd::Eof { sess: session, base }); });
}

/// Tunnel server: accepts authenticated fountain streams on `listen` and connects each to its
/// target over TCP. Blocks forever.
pub fn run_server(listen: SocketAddr, key: &[u8]) -> io::Result<()> {
    let sock = UdpSocket::bind(listen)?;
    let (ctx, crx) = mpsc::channel();
    let ctx2 = ctx.clone();
    // Connections opened in advance ("warm"), kept for 10 s for the client's next open.
    let pool: Arc<Mutex<HashMap<String, Vec<(TcpStream, u64)>>>> = Arc::new(Mutex::new(HashMap::new()));
    let on_target: engine::OnTarget = Box::new(move |sess, base, target| {
        let ctx = ctx2.clone();
        let pool = pool.clone();
        std::thread::spawn(move || {
            let queued = Arc::new(AtomicUsize::new(0));
            let now = ut_core::clock::now_us();
            if let Some(t) = target.strip_prefix('?') {
                let conn = t.to_socket_addrs().ok().and_then(|mut a| a.next()).and_then(|a| TcpStream::connect_timeout(&a, Duration::from_secs(10)).ok());
                let ok = conn.is_some();
                if let (Some(c), Ok(mut p)) = (conn, pool.lock()) { let _ = c.set_nodelay(true); p.entry(t.to_string()).or_default().push((c, now)); }
                let _ = ctx.send(Cmd::Attach { sess, base, ok, to_app: None, queued });
                return;
            }
            let warmed = pool.lock().ok().and_then(|mut p| {
                let v = p.get_mut(&target)?;
                v.retain(|(_, t)| now.saturating_sub(*t) < 10_000_000);
                v.pop().map(|(c, _)| c)
            });
            let conn = warmed.or_else(|| target.to_socket_addrs().ok().and_then(|mut a| a.next())
                .and_then(|a| TcpStream::connect_timeout(&a, Duration::from_secs(10)).ok()));
            let Some(tcp) = conn else {
                let _ = ctx.send(Cmd::Attach { sess, base, ok: false, to_app: None, queued });
                return;
            };
            let _ = tcp.set_nodelay(true);
            let (atx, arx) = mpsc::channel();
            let _ = ctx.send(Cmd::Attach { sess, base, ok: true, to_app: Some(atx), queued: queued.clone() });
            let Ok(rd) = tcp.try_clone() else { return };
            let c2 = ctx.clone();
            std::thread::spawn(move || pump_reader(rd, sess, base, c2, queued));
            pump_writer(tcp, arx);
        });
    });
    let engine = Engine::server(sock, key, crx, on_target)?;
    drop(ctx);
    engine.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Habits;
    #[test]
    fn habits_predict_after_two_repeats() {
        let mut h = Habits::default();
        let mut t = 0u64;
        let mut open = |h: &mut Habits, s: &str| { t += 1_000_000; h.on_open(s, t) };
        assert!(open(&mut h, "news:443").is_empty());
        open(&mut h, "images:443");
        open(&mut h, "news:443");
        open(&mut h, "images:443");
        assert_eq!(open(&mut h, "news:443"), vec!["images:443".to_string()], "after news, images usually follows");
        assert!(open(&mut h, "other:443").is_empty());
    }
}
