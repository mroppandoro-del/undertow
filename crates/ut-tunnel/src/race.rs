//! Handshake racing: open a secure (TLS) connection over several lanes at once and keep the one
//! whose answer arrives whole first.
//!
//! Opening a secure site takes several round trips, and one lost packet in any of them costs a
//! fraction of a second to several seconds. But the app's first message, the ClientHello, is
//! sent in the clear and commits it to nothing. So Undertow can send that same message to the
//! site over more than one connection, and hold back every answer until one is complete. Only
//! that one is passed on; the others are dropped. The app sees a single, ordinary connection,
//! the encryption stays end to end, and the site needs no change.
//!
//! What makes it safe: nothing the app sent after the ClientHello is ever repeated, and a
//! ClientHello that carries early data (0-RTT, a real request) is never sent twice.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const LANES: usize = 4;
const GIVE_UP: Duration = Duration::from_secs(12);
/// An answer that ends on a record boundary and stays quiet this long is taken as complete.
const QUIET: Duration = Duration::from_millis(6);

/// How the app's first bytes look.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Hello { /// More bytes are needed to tell.
    Partial, /// A complete ClientHello that may be repeated.
    Raceable, /// Anything else: not TLS, early data, or unusual.
    Other }

pub fn classify(b: &[u8]) -> Hello {
    if b.is_empty() { return Hello::Partial; }
    if b[0] != 0x16 { return Hello::Other; }
    if b.len() < 9 { return Hello::Partial; }
    let rec = 5 + u16::from_be_bytes([b[3], b[4]]) as usize;
    let msg = u32::from_be_bytes([0, b[6], b[7], b[8]]) as usize;
    if b[5] != 1 || msg + 9 != rec { return Hello::Other; }
    if b.len() < rec { return Hello::Partial; }
    if b.len() > rec { return Hello::Other; } // something follows: possibly early data
    match early_data(&b[9..rec]) { Some(false) => Hello::Raceable, _ => Hello::Other }
}

/// Whether a ClientHello body offers early data (extension 42). None if malformed.
fn early_data(b: &[u8]) -> Option<bool> {
    let mut p = 34; // version, random
    p += 1 + *b.get(p)? as usize; // session id
    p += 2 + u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]) as usize; // cipher suites
    p += 1 + *b.get(p)? as usize; // compression
    if p == b.len() { return Some(false); }
    p += 2;
    while p < b.len() {
        let (kind, len) = (u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]), u16::from_be_bytes([*b.get(p + 2)?, *b.get(p + 3)?]) as usize);
        if kind == 42 { return Some(true); }
        p += 4 + len;
    }
    (p == b.len()).then_some(false)
}

/// Do these bytes end exactly at the end of a TLS record?
fn whole(b: &[u8]) -> bool {
    let mut p = 0;
    while p + 5 <= b.len() { p += 5 + u16::from_be_bytes([b[p + 3], b[p + 4]]) as usize; }
    p == b.len() && p > 0
}

/// What past openings taught: per site, how long an answer takes and how big it is.
#[derive(Default)]
pub struct Memory { sites: Mutex<HashMap<String, (f64, usize)>>, usual_ms: Mutex<f64>, trouble: Mutex<f64> }

impl Memory {
    /// Openings have been running late recently: the line is losing packets, whatever the cause
    /// (weak Wi-Fi, a neighbour's download). One late opening counts for the next several.
    fn troubled(&self) -> bool { *self.trouble.lock().unwrap() > 0.05 }
    fn note(&self, late: bool) { let mut t = self.trouble.lock().unwrap(); *t = 0.85 * *t + if late { 0.15 } else { 0.0 }; }

    fn patience(&self, site: &str) -> (Duration, usize) {
        let known = self.sites.lock().unwrap().get(site).copied();
        let usual = *self.usual_ms.lock().unwrap();
        let ms = match known { Some((ms, _)) => ms * 1.5 + 20.0, None if usual > 0.0 => usual * 2.0 + 20.0, None => 250.0 };
        (Duration::from_secs_f64(ms.clamp(60.0, 600.0) / 1e3), known.map_or(usize::MAX, |k| k.1))
    }
    fn learn(&self, site: &str, ms: f64, size: usize) {
        let mut u = self.usual_ms.lock().unwrap();
        *u = if *u == 0.0 { ms } else { 0.9 * *u + 0.1 * ms };
        let mut s = self.sites.lock().unwrap();
        if s.len() > 4096 { s.clear(); }
        let e = s.entry(site.to_string()).or_insert((ms, size));
        // Best time seen, drifting up slowly: the site's normal, not its bad moments.
        *e = (ms.min(e.0 * 1.1), size);
    }
}

pub struct Won { pub net: TcpStream, pub answer: Vec<u8>, /// A lane started later, because no answer had come in time, saved this one.
    pub rescued: bool }

type Finish = (usize, io::Result<(TcpStream, Vec<u8>, f64)>);

/// Race `hello` to `addrs`. `ready` is a connection that is already open, if there is one.
/// `busy`: the line is losing packets right now, so start two lanes at once.
pub fn race(site: &str, addrs: &[SocketAddr], ready: Option<TcpStream>, hello: &[u8], busy: bool, mem: &Memory) -> io::Result<Won> {
    if addrs.is_empty() { return Err(io::ErrorKind::NotFound.into()); }
    let (patience, size) = mem.patience(site);
    let hello: Arc<[u8]> = hello.into();
    let won = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Finish>();
    let end = Instant::now() + GIVE_UP;
    let (mut started, mut failed) = (0, 0);
    let mut ready = ready;
    let mut start = |started: &mut usize| {
        let (lane, addr, net) = (*started, addrs[*started % addrs.len()], ready.take());
        let (hello, won, tx) = (hello.clone(), won.clone(), tx.clone());
        *started += 1;
        std::thread::spawn(move || { let r = run_lane(addr, net, &hello, &won, size); let _ = tx.send((lane, r)); });
    };
    start(&mut started);
    if busy || mem.troubled() { start(&mut started); }
    let (first, begun) = (started, Instant::now());
    let mut next = Instant::now() + patience;
    let mut gap = patience;
    let mut last = io::Error::from(io::ErrorKind::TimedOut);
    loop {
        let until = if started < LANES { next.min(end) } else { end };
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok((lane, Ok((net, answer, ms)))) => {
                mem.learn(site, ms, answer.len());
                mem.note(begun.elapsed() > patience);
                return Ok(Won { net, answer, rescued: lane >= first });
            }
            Ok((_, Err(e))) => {
                failed += 1;
                last = e;
                if started < LANES.min(addrs.len() + 1) { start(&mut started); } else if failed == started { break; }
            }
            Err(_) if Instant::now() >= end => break,
            Err(_) => { if started < LANES { start(&mut started); } gap *= 2; next = Instant::now() + gap; }
        }
    }
    won.store(true, SeqCst);
    Err(last)
}

fn run_lane(addr: SocketAddr, net: Option<TcpStream>, hello: &[u8], won: &AtomicBool, size: usize) -> io::Result<(TcpStream, Vec<u8>, f64)> {
    let lost = || io::Error::from(io::ErrorKind::Interrupted);
    let t0 = Instant::now();
    let mut s = match net { Some(s) => s, None => TcpStream::connect_timeout(&addr, GIVE_UP)? };
    let _ = s.set_nodelay(true);
    if won.load(SeqCst) { return Err(lost()); }
    s.write_all(hello)?;
    // Until the first byte, wait in the system (instant wake-up), looking up now and then to see
    // whether another lane has won.
    s.set_read_timeout(Some(Duration::from_millis(250)))?;
    let mut polling = false;
    let (mut got, mut buf) = (Vec::with_capacity(8192), [0u8; 8192]);
    let mut heard = Instant::now();
    loop {
        match s.read(&mut buf) {
            Ok(0) if got.is_empty() => return Err(io::ErrorKind::ConnectionReset.into()),
            Ok(0) => break,
            Ok(n) => { got.extend_from_slice(&buf[..n]); heard = Instant::now(); if (got.len().saturating_add(16) >= size && whole(&got)) || got.len() > 64 * 1024 { break; }
                if !polling { s.set_nonblocking(true)?; polling = true; }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if !got.is_empty() && whole(&got) && heard.elapsed() >= QUIET { break; }
                if won.load(SeqCst) || t0.elapsed() > GIVE_UP { let _ = s.shutdown(Shutdown::Both); return Err(lost()); }
                if polling { std::thread::sleep(Duration::from_millis(1)); }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if won.swap(true, SeqCst) { let _ = s.shutdown(Shutdown::Both); return Err(lost()); }
    s.set_nonblocking(false)?;
    s.set_read_timeout(None)?;
    Ok((s, got, t0.elapsed().as_secs_f64() * 1e3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    fn hello(ext: &[u8]) -> Vec<u8> {
        let mut b = vec![3, 3]; b.extend([7; 32]); b.push(0); b.extend([0, 2, 0x13, 1, 1, 0]);
        b.extend((ext.len() as u16).to_be_bytes()); b.extend(ext);
        let mut m = vec![1, 0]; m.extend((b.len() as u16).to_be_bytes()); m.extend(b);
        let mut r = vec![0x16, 3, 1]; r.extend((m.len() as u16).to_be_bytes()); r.extend(m); r
    }

    #[test]
    fn only_plain_hellos_are_ever_repeated() {
        let h = hello(&[0, 43, 0, 1, 9]);
        assert_eq!(classify(&h), Hello::Raceable);
        for n in 0..h.len() { assert_eq!(classify(&h[..n]), Hello::Partial, "{n}"); }
        assert_eq!(classify(&hello(&[0, 42, 0, 0])), Hello::Other, "early data is a real request");
        assert_eq!(classify(&[h.clone(), vec![0x17, 3, 3, 0, 1, 0]].concat()), Hello::Other);
        assert_eq!(classify(&hello(&[0, 43, 0, 99, 1])), Hello::Other, "malformed");
        assert_eq!(classify(b"GET / HTTP/1.1"), Hello::Other);
    }

    /// First lane: the answer stops halfway (a lost packet). The race must not commit to it.
    #[test]
    fn a_half_answer_loses_to_a_whole_one() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let hellos = Arc::new(AtomicUsize::new(0));
        let h2 = hellos.clone();
        std::thread::spawn(move || for (k, c) in l.incoming().flatten().enumerate() {
            let hellos = h2.clone();
            std::thread::spawn(move || {
                let mut c = c;
                let mut b = [0u8; 500];
                if c.read(&mut b).unwrap_or(0) == 0 { return; }
                hellos.fetch_add(1, SeqCst);
                let answer = [&[0x16, 3, 3, 0, 3, k as u8, 1, 1][..], &[0x17, 3, 3, 0, 2, 5, 5]].concat();
                if k == 0 { let _ = c.write_all(&answer[..10]); std::thread::sleep(Duration::from_secs(3)); } else { let _ = c.write_all(&answer); }
                let _ = c.read(&mut b);
            });
        });
        for busy in [false, true] {
            let t = Instant::now();
            let w = race("x", &[at], None, &hello(&[]), busy, &Memory::default()).unwrap();
            assert_eq!(w.answer.len(), 15);
            assert!(t.elapsed() < Duration::from_millis(1000), "{:?}", t.elapsed());
        }
        assert!(hellos.load(SeqCst) >= 3);
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(race("y", &[dead], None, &hello(&[]), false, &Memory::default()).is_err());
    }

    #[test]
    fn a_late_opening_doubles_the_next_ones_for_a_while() {
        let m = Memory::default();
        assert!(!m.troubled());
        m.note(true);
        let mut n = 0;
        while m.troubled() { m.note(false); n += 1; }
        assert!((4..12).contains(&n), "{n}");
    }
}
