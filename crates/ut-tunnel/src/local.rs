//! Serverless mode: the same proxy front door (SOCKS5 + HTTP on one port), with no tunnel
//! server at all. Connections go straight to their targets, but faster to open:
//!
//! - **Pre-warming:** the habit predictor learns which connection usually follows which and
//!   opens those before the app asks; the app then gets a connection that is already up (no
//!   DNS lookup, no TCP handshake wait).
//! - **Hedged connects:** a lost connection request is repeated after a fraction of a second,
//!   not the system's full second, to the site's next address if it has several.
//! - **Lag shield** (see `shield`): big transfers are held just below the point where they
//!   would make everything else lag.
//! - Game-mode UDP is relayed directly (no protection is possible without a far end).

use crate::race::{self, Hello};
use crate::{dns, game, proxy_request, Door, Habits, ProxyReq};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use crate::shield::{Meter, Shield};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WARM_KEEP: Duration = Duration::from_secs(10);
const RACE_HEAD_START: Duration = Duration::from_millis(150);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Ready connections opened in advance, by target.
#[derive(Default)]
struct Pool { ready: HashMap<String, Vec<(TcpStream, Instant)>> }

impl Pool {
    fn take(&mut self, target: &str) -> Option<TcpStream> {
        let v = self.ready.get_mut(target)?;
        while let Some((s, t)) = v.pop() {
            if t.elapsed() < WARM_KEEP && alive(&s) { return Some(s); }
        }
        None
    }
    fn put(&mut self, target: String, s: TcpStream) {
        let v = self.ready.entry(target).or_default();
        v.retain(|(_, t)| t.elapsed() < WARM_KEEP);
        if v.len() < 2 { v.push((s, Instant::now())); }
        if self.ready.len() > 256 { self.ready.retain(|_, v| !v.is_empty()); }
    }
}

/// A pooled connection is still usable if the far side hasn't closed it.
fn alive(s: &TcpStream) -> bool {
    let _ = s.set_nonblocking(true);
    let mut b = [0u8; 1];
    let ok = matches!(s.peek(&mut b), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock);
    let _ = s.set_nonblocking(false);
    ok
}

/// Connect to `target` ("host:port") without ever sitting out a lost first packet. The system
/// waits a full second before repeating a lost connection request; here another request goes
/// out after `gap` (then twice that, and so on), to the next address if there are several, and
/// the first answer wins. A request that fails outright starts the next one immediately.
pub fn race_connect(target: &str) -> io::Result<TcpStream> { hedged_connect(target, RACE_HEAD_START, 4).map(|x| x.0) }

fn hedged_connect(target: &str, gap: Duration, tries: usize) -> io::Result<(TcpStream, bool)> {
    let addrs = dns::resolve(target)?;
    if addrs.is_empty() { return Err(io::ErrorKind::NotFound.into()); }
    let tries = tries.max(1);
    let (tx, rx) = mpsc::channel();
    let end = Instant::now() + CONNECT_TIMEOUT;
    let (mut sent, mut failed, mut wait) = (0, 0, gap);
    let mut last = io::Error::from(io::ErrorKind::TimedOut);
    loop {
        if sent < tries {
            let (a, tx, retry) = (addrs[sent % addrs.len()], tx.clone(), sent > 0);
            sent += 1;
            std::thread::spawn(move || { let _ = tx.send(TcpStream::connect_timeout(&a, CONNECT_TIMEOUT).map(|s| (s, retry))); });
        }
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(if sent < tries { wait.min(left) } else { left }) {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(e)) => { failed += 1; last = e; if failed >= sent && sent >= tries.min(addrs.len()) { return Err(last); } }
            Err(_) if left.is_zero() => return Err(last),
            Err(_) => wait *= 2,
        }
    }
}

/// Live state of the proxy, for the app's page.
pub struct Hub { pub shield: Arc<Shield>, pub opened: AtomicU64, pub prewarmed: AtomicU64, pub active: AtomicU64, /// Connections won by an early retry: the first request got no answer in time.
    pub rescued: AtomicU64, /// Secure connections opened by handshake racing.
    pub raced: AtomicU64, tries: usize, memory: race::Memory, racing: bool }

impl Hub {
    /// `shield`: hold bulk transfers back when they cause lag. `hedge`: repeat lost connection requests early.
    pub fn new(shield: bool, hedge: bool) -> Arc<Hub> {
        Arc::new(Hub { shield: Shield::new(shield), opened: AtomicU64::new(0), prewarmed: AtomicU64::new(0), active: AtomicU64::new(0), rescued: AtomicU64::new(0), raced: AtomicU64::new(0), tries: if hedge { 4 } else { 1 }, memory: race::Memory::default(), racing: hedge && std::env::var_os("UNDERTOW_NO_RACE").is_none() })
    }
}

/// Run the serverless proxy on `listen`. Blocks forever. (UNDERTOW_NO_SHIELD / UNDERTOW_NO_HEDGE
/// switch those parts off, for comparisons.)
pub fn run_local(listen: SocketAddr) -> io::Result<()> {
    run_local_on(vec![TcpListener::bind(listen)?], Hub::new(std::env::var_os("UNDERTOW_NO_SHIELD").is_none(), std::env::var_os("UNDERTOW_NO_HEDGE").is_none()))
}

/// The same on listeners that are already open; several ports share one state.
pub fn run_local_on(listeners: Vec<TcpListener>, hub: Arc<Hub>) -> io::Result<()> {
    let pool = Arc::new(Mutex::new(Pool::default()));
    let habits = Arc::new(Mutex::new(Habits::default()));
    let hs: Vec<_> = listeners.into_iter().map(|l| { let (p, h, u) = (pool.clone(), habits.clone(), hub.clone()); std::thread::spawn(move || accept_loop(l, p, h, u, std::env::var_os("UNDERTOW_NO_PREDICT").is_none())) }).collect();
    for h in hs { let _ = h.join(); }
    Ok(())
}

/// One more listener on the same state that never guesses ahead and whose traffic teaches no
/// habits: for measuring.
pub fn run_local_unpredicted(listener: TcpListener, hub: Arc<Hub>) { accept_loop(listener, Default::default(), Default::default(), hub, false) }

fn accept_loop(listener: TcpListener, pool: Arc<Mutex<Pool>>, habits: Arc<Mutex<Habits>>, hub: Arc<Hub>, predict: bool) {
    let log = std::env::var_os("UNDERTOW_LOG").is_some();
    for conn in listener.incoming() {
        let Ok(mut app) = conn else { continue };
        let (pool, habits, hub) = (pool.clone(), habits.clone(), hub.clone());
        std::thread::spawn(move || {
            let _ = app.set_nodelay(true);
            let (target, door, early) = match proxy_request(&mut app) {
                Ok(ProxyReq::Connect { target, door, early }) => (target, door, early),
                Ok(ProxyReq::Udp) => { udp_relay(app); return; }
                Err(_) => return,
            };
            let predicted = habits.lock().map(|mut h| h.on_open(&target, ut_core::clock::now_us())).unwrap_or_default();
            for p in predicted.into_iter().filter(|_| predict) {
                let pool = pool.clone();
                let tries = hub.tries;
                std::thread::spawn(move || { if let Ok((s, _)) = hedged_connect(&p, RACE_HEAD_START, tries) { let _ = s.set_nodelay(true); if let Ok(mut g) = pool.lock() { g.put(p, s); } } });
            }
            let pooled = pool.lock().ok().and_then(|mut g| g.take(&target));
            if log { eprintln!("{} {target}{}", match door { Door::Socks => "socks", Door::HttpConnect => "https", Door::HttpPlain => "http " }, if pooled.is_some() { "  (pre-warmed)" } else { "" }); }
            hub.opened.fetch_add(1, Relaxed);
            if pooled.is_some() { hub.prewarmed.fetch_add(1, Relaxed); }
            let mut pooled = pooled;
            let mut early = early;
            let mut replied = false;
            if hub.racing && target.ends_with(":443") && !matches!(door, Door::HttpPlain) {
                // Say "connected" right away so the app hands over its ClientHello, and look the
                // address up meanwhile.
                if app.write_all(door.reply(true)).is_err() { return; }
                replied = true;
                let t2 = target.clone();
                let lookup = std::thread::spawn(move || dns::resolve(&t2));
                if read_hello(&mut app, &mut early) == Hello::Raceable {
                    let Ok(Ok(addrs)) = lookup.join() else { return };
                    let Ok(w) = race::race(&target, &addrs, pooled.take(), &early, hub.shield.busy(), &hub.memory) else { return };
                    hub.raced.fetch_add(1, Relaxed);
                    if w.rescued { hub.rescued.fetch_add(1, Relaxed); }
                    if app.write_all(&w.answer).is_err() { return; }
                    hub.active.fetch_add(1, Relaxed);
                    splice(app, w.net, &hub.shield);
                    hub.active.fetch_sub(1, Relaxed);
                    return;
                }
            }
            let up = match pooled { Some(s) => Ok(s), None => hedged_connect(&target, RACE_HEAD_START, hub.tries).map(|(s, retry)| { if retry { hub.rescued.fetch_add(1, Relaxed); } s }) };
            let Ok(mut up) = up else { if !replied { let _ = app.write_all(door.reply(false)); } return };
            let _ = up.set_nodelay(true);
            if !replied && app.write_all(door.reply(true)).is_err() { return; }
            if !early.is_empty() && up.write_all(&early).is_err() { return; }
            hub.active.fetch_add(1, Relaxed);
            splice(app, up, &hub.shield);
            hub.active.fetch_sub(1, Relaxed);
        });
    }
}

/// Collect the app's first message. Gives up quickly when it isn't a ClientHello, or when the
/// app is waiting for the other side to speak first.
fn read_hello(app: &mut TcpStream, early: &mut Vec<u8>) -> Hello {
    let _ = app.set_read_timeout(Some(Duration::from_millis(300)));
    let mut b = [0u8; 4096];
    let kind = loop {
        match race::classify(early) { Hello::Partial => {} k => break k }
        match app.read(&mut b) { Ok(n) if n > 0 => early.extend_from_slice(&b[..n]), _ => break Hello::Other }
    };
    let _ = app.set_read_timeout(None);
    kind
}

/// Copy both ways until either side closes, under the lag shield.
fn splice(app: TcpStream, net: TcpStream, shield: &Arc<Shield>) {
    let (Ok(app2), Ok(net2)) = (app.try_clone(), net.try_clone()) else { return };
    let s2 = shield.clone();
    let h = std::thread::spawn(move || pump(app2, net2, s2.meter(false)));
    pump(net, app, shield.meter(true));
    let _ = h.join();
}

fn pump(mut from: TcpStream, mut to: TcpStream, mut meter: Meter<'_>) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => { let _ = to.shutdown(Shutdown::Write); return; }
            Ok(n) => { meter.moved(n); if to.write_all(&buf[..n]).is_err() { break; } }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    // A broken side ends the whole connection, so the other direction doesn't hang around.
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

/// SOCKS5 UDP ASSOCIATE without a far end: relay datagrams directly.
fn udp_relay(mut ctl: TcpStream) {
    let ip = ctl.local_addr().map(|a| a.ip()).unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let (Ok(app_side), Ok(net)) = (UdpSocket::bind(SocketAddr::new(ip, 0)), UdpSocket::bind("0.0.0.0:0")) else { let _ = ctl.write_all(Door::Socks.reply(false)); return };
    let Ok(at) = app_side.local_addr() else { return };
    let mut reply = vec![5, 0, 0];
    reply.extend_from_slice(&game::addr_bytes(at));
    if ctl.write_all(&reply).is_err() { return; }
    let _ = app_side.set_read_timeout(Some(Duration::from_millis(20)));
    let _ = net.set_read_timeout(Some(Duration::from_millis(20)));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d2 = done.clone();
    std::thread::spawn(move || { let mut b = [0u8; 64]; while matches!(ctl.read(&mut b), Ok(n) if n > 0) {} d2.store(true, std::sync::atomic::Ordering::Relaxed); });
    let mut app_addr = None;
    let mut buf = vec![0u8; 65536];
    let mut resolved: HashMap<Vec<u8>, SocketAddr> = HashMap::new();
    while !done.load(std::sync::atomic::Ordering::Relaxed) {
        while let Ok((n, from)) = app_side.recv_from(&mut buf) {
            if n < 4 || buf[2] != 0 { continue; }
            let Some(al) = game::addr_len(&buf[3..n]) else { continue };
            app_addr = Some(from);
            let key = buf[3..3 + al].to_vec();
            let to = match resolved.get(&key) { Some(a) => Some(*a), None => { let r = game::resolve(&key); if let Some(a) = r { resolved.insert(key, a); } r } };
            if let Some(to) = to { let _ = net.send_to(&buf[3 + al..n], to); }
        }
        while let Ok((n, from)) = net.recv_from(&mut buf) {
            let Some(app) = app_addr else { continue };
            let mut out = vec![0, 0, 0];
            out.extend_from_slice(&game::addr_bytes(from));
            out.extend_from_slice(&buf[..n]);
            let _ = app_side.send_to(&out, app);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refused_connections_fail_fast() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let t = Instant::now();
        assert!(race_connect(&dead.to_string()).is_err());
        assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    }
}
