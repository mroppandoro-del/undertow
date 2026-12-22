//! Finding a site's address without ever sitting out a lost packet.
//!
//! The system's own lookup always goes first (it knows the hosts file, VPNs and work networks).
//! If it hasn't answered in a moment, the same question goes straight to the router, repeated
//! every fraction of a second, instead of the system's one-second wait. Addresses already seen
//! are remembered (in memory only): fresh ones are used at once, older ones only when the new
//! lookup is slow (as in RFC 8767), while it finishes in the background.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(60);
const STALE: Duration = Duration::from_secs(6 * 3600);
const PATIENCE: Duration = Duration::from_millis(100);

static ROUTER: OnceLock<IpAddr> = OnceLock::new();
static SEEN: Mutex<Option<HashMap<String, (Vec<IpAddr>, Instant)>>> = Mutex::new(None);

/// Where to repeat slow lookups: the router's address.
pub fn use_router(ip: IpAddr) { let _ = ROUTER.set(ip); }

/// Addresses of "host:port".
pub fn resolve(target: &str) -> io::Result<Vec<SocketAddr>> {
    let (host, port) = target.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?))).ok_or(io::ErrorKind::InvalidInput)?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() { return Ok(vec![SocketAddr::new(ip, port)]); }
    let key = host.to_ascii_lowercase();
    let old = SEEN.lock().unwrap().as_ref().and_then(|m| m.get(&key).cloned());
    let with_port = |v: Vec<IpAddr>| v.into_iter().map(|ip| SocketAddr::new(ip, port)).collect();
    if let Some((ips, at)) = &old { if at.elapsed() < FRESH { return Ok(with_port(ips.clone())); } }
    let old = old.filter(|(_, at)| at.elapsed() < STALE).map(|x| x.0);

    let (tx, rx) = mpsc::channel::<io::Result<Vec<IpAddr>>>();
    let (t1, k1) = (tx.clone(), key.clone());
    std::thread::spawn(move || {
        let r = (k1.as_str(), port).to_socket_addrs().map(|a| a.map(|x| x.ip()).collect::<Vec<_>>());
        if let Ok(v) = &r { remember(&k1, v); }
        let _ = t1.send(r);
    });
    match rx.recv_timeout(PATIENCE) {
        Ok(Ok(v)) if !v.is_empty() => return Ok(with_port(v)),
        Ok(Ok(_)) => return Err(io::ErrorKind::NotFound.into()),
        Ok(Err(e)) => return Err(e), // the system is sure: no such name
        Err(_) => {}
    }
    if let Some(v) = old { return Ok(with_port(v)); }
    // Only ordinary internet names go to the router directly.
    if let Some(&router) = ROUTER.get().filter(|_| key.contains('.')) {
        let k = key.clone();
        std::thread::spawn(move || if let Some(v) = ask(SocketAddr::new(router, 53), &k, 5, Duration::from_millis(120)) { remember(&k, &v); let _ = tx.send(Ok(v)); });
    } else { drop(tx); }
    match rx.recv_timeout(Duration::from_secs(12)) {
        Ok(Ok(v)) if !v.is_empty() => Ok(with_port(v)),
        Ok(Err(e)) => Err(e),
        _ => Err(io::ErrorKind::NotFound.into()),
    }
}

fn remember(host: &str, ips: &[IpAddr]) {
    if ips.is_empty() { return; }
    let mut g = SEEN.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() > 4096 { m.retain(|_, v| v.1.elapsed() < FRESH); }
    m.insert(host.to_string(), (ips.to_vec(), Instant::now()));
}

/// Ask `server` for the IPv4 addresses of `host`, repeating the question every `gap`.
fn ask(server: SocketAddr, host: &str, times: u32, gap: Duration) -> Option<Vec<IpAddr>> {
    use std::hash::{BuildHasher, Hasher};
    let id = std::collections::hash_map::RandomState::new().build_hasher().finish() as u16;
    let mut q = id.to_be_bytes().to_vec();
    q.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() { return None; }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    let s = UdpSocket::bind(if server.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).ok()?;
    s.connect(server).ok()?;
    s.set_nonblocking(true).ok()?;
    let mut b = [0u8; 1500];
    for _ in 0..times {
        let _ = s.send(&q);
        let end = Instant::now() + gap;
        while Instant::now() < end {
            match s.recv(&mut b) {
                Ok(n) => if let Some(v) = answers(&b[..n], &q) { return Some(v); },
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }
    None
}

/// The A records in a reply to `query`; None if it isn't a usable reply to exactly that query.
fn answers(b: &[u8], query: &[u8]) -> Option<Vec<IpAddr>> {
    let u16at = |i: usize| Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as usize);
    if b.len() < query.len() || b[..2] != query[..2] || b[2] & 0x80 == 0 || b[3] & 0x0f != 0 { return None; }
    if !b[12..query.len()].eq_ignore_ascii_case(&query[12..]) { return None; }
    let mut p = query.len();
    let mut out = Vec::new();
    for _ in 0..u16at(6)? {
        loop { // skip the name
            let l = *b.get(p)?;
            if l & 0xc0 == 0xc0 { p += 2; break; }
            p += 1 + l as usize;
            if l == 0 { break; }
        }
        let (kind, len) = (u16at(p)?, u16at(p + 8)?);
        let data = b.get(p + 10..p + 10 + len)?;
        if kind == 1 && len == 4 { out.push(IpAddr::V4(Ipv4Addr::new(data[0], data[1], data[2], data[3]))); }
        p += 10 + len;
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_lost_question_is_repeated_quickly() {
        let srv = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = srv.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 512];
            let _ = srv.recv_from(&mut b); // the first question is "lost"
            let (n, from) = srv.recv_from(&mut b).unwrap();
            let mut r = b[..n].to_vec();
            let _ = srv.send_to(&[&[9, 9], &r[2..]].concat(), from); // a forged reply: wrong id
            r[2] = 0x81; r[3] = 0x80; r[7] = 2;
            r.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9, 0, 2, 0xc0, 12]); // CNAME, skipped
            r.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 93, 184, 216, 34]);
            let _ = srv.send_to(&r, from);
        });
        let t = Instant::now();
        assert_eq!(ask(at, "Example.com", 5, Duration::from_millis(60)), Some(vec!["93.184.216.34".parse().unwrap()]));
        assert!(t.elapsed() < Duration::from_millis(400));
        assert!(answers(&[0; 20], &[0; 12]).is_none());
        assert_eq!(resolve("127.0.0.1:80").unwrap(), vec!["127.0.0.1:80".parse().unwrap()]);
        assert_eq!(resolve("[::1]:80").unwrap(), vec!["[::1]:80".parse().unwrap()]);
    }
}
