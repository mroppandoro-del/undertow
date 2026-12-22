//! `undertow get URL`: download one file over many connections and several routes at once, with
//! no server of our own. Works with any web server that supports ranges (almost all do).
//!
//! Why it's faster: one TCP connection slows down sharply on every loss and is often capped per
//! connection by the server; N connections each get their own share, so on a lossy link or a
//! per-connection-capped server the file arrives up to N times faster. With `--via IP1,IP2`
//! (e.g. Wi-Fi + phone tether) the connections are spread over both adapters: single-ended
//! multipath, no server needed. Pieces are handed out on demand (fast connections take more),
//! and at the end idle connections race the slowest remaining pieces ("endgame", as in
//! BitTorrent), so one stuck connection never holds up the whole file.
//!
//! Transport is the `curl` that ships with Windows 10+ and macOS (TLS included); nothing is installed.

use crate::args::Args;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn curl() -> String {
    let sys = r"C:\Windows\System32\curl.exe";
    if cfg!(windows) && std::path::Path::new(sys).exists() { sys.into() } else { "curl".into() }
}

/// What the server says about the file.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe { pub size: Option<u64>, pub ranges: bool, pub url: String }

/// Ask for byte 0 only: a 206 with `Content-Range: bytes 0-0/N` means ranges work and size is N.
pub fn probe(url: &str, via: Option<&str>) -> Result<Probe, String> {
    let mut c = Command::new(curl());
    c.args(["-sS", "-L", "--max-time", "20", "-r", "0-0", "-D", "-", "-o", if cfg!(windows) { "NUL" } else { "/dev/null" }, "-w", "\nUNDERTOW-URL:%{url_effective}\n"]);
    if let Some(v) = via { c.args(["--interface", v]); }
    let o = c.arg(url).output().map_err(|e| format!("running curl: {e}"))?;
    if !o.status.success() { return Err(format!("curl: {}", String::from_utf8_lossy(&o.stderr).trim())); }
    Ok(parse_probe(&String::from_utf8_lossy(&o.stdout), url))
}

pub fn parse_probe(out: &str, url: &str) -> Probe {
    // With -L there may be several header blocks; the last one is the file's.
    let last = out.rsplit("HTTP/").next().unwrap_or("");
    let status: u32 = last.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let header = |name: &str| last.lines().find_map(|l| { let (k, v) = l.split_once(':')?; k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string()) });
    let final_url = out.lines().find_map(|l| l.strip_prefix("UNDERTOW-URL:")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| url.to_string());
    if status == 206 {
        let size = header("content-range").and_then(|v| v.rsplit('/').next().and_then(|n| n.trim().parse().ok()));
        Probe { size, ranges: size.is_some(), url: final_url }
    } else {
        Probe { size: header("content-length").and_then(|v| v.parse().ok()), ranges: false, url: final_url }
    }
}

/// Pieces smaller than twice this are raced instead of split.
const MIN_SPLIT: u64 = 256 * 1024;

/// A connection that moves nothing for this long is given up and its piece continued by another.
const STALL_SECS: &str = "20";

/// A range of the file. `[start.., pos)` is on disk; `pos..=end` is still to come.
struct Piece { pos: u64, end: u64, attempts: Vec<Arc<Mutex<Option<Child>>>> }
impl Piece {
    fn left(&self) -> u64 { (self.end + 1).saturating_sub(self.pos) }
    fn done(&self) -> bool { self.left() == 0 }
}

/// Live progress, readable while the download runs.
#[derive(Default)]
pub struct Progress { pub got: AtomicU64, pub total: AtomicU64 }

/// Shared download state.
struct State<'a> { pieces: Mutex<Vec<Piece>>, file: Mutex<File>, size: u64, progress: &'a Progress, failed: AtomicBool, per_route: Vec<AtomicU64>, raced: AtomicU64, working: AtomicU64 }

pub struct Outcome { pub bytes: u64, /// What actually crossed the line (less than `bytes` when an old version could be reused).
    pub fetched: u64, pub secs: f64, pub per_route: Vec<u64>, pub raced: u32 }

/// Download `url` to `out` with `conns` connections spread over `vias` (None = default route).
pub fn download(url: &str, out: &str, conns: usize, vias: &[Option<String>], quiet: bool) -> Result<Outcome, String> {
    download_with(url, out, conns, vias, quiet, &Progress::default())
}

/// The same, reporting progress. The file appears under its real name only once complete.
pub fn download_with(url: &str, out: &str, conns: usize, vias: &[Option<String>], quiet: bool, progress: &Progress) -> Result<Outcome, String> {
    if let Some(o) = crate::update::try_update(url, out, quiet, progress) { return Ok(o); }
    let part = format!("{out}.part");
    let r = fetch(url, &part, conns.max(1), vias, quiet, progress).and_then(|o| std::fs::rename(&part, out).map(|_| o).map_err(|e| format!("{out}: {e}")));
    if r.is_err() { let _ = std::fs::remove_file(&part); }
    r
}

fn fetch(url: &str, out: &str, conns: usize, vias: &[Option<String>], quiet: bool, progress: &Progress) -> Result<Outcome, String> {
    let p = probe(url, vias.first().cloned().flatten().as_deref())?;
    let t0 = Instant::now();
    let file = File::create(out).map_err(|e| format!("{out}: {e}"))?;
    progress.total.store(p.size.unwrap_or(0), Ordering::Relaxed);
    let (Some(size), true) = (p.size, p.ranges && conns > 1) else {
        // No ranges (or one connection asked for): a plain single download.
        drop(file);
        let mut c = Command::new(curl());
        c.args(["-sS", "-L", "--fail", "-o", out]);
        if let Some(Some(v)) = vias.first() { c.args(["--interface", v]); }
        let mut ch = c.arg(&p.url).spawn().map_err(|e| e.to_string())?;
        let st = loop {
            if let Some(st) = ch.try_wait().map_err(|e| e.to_string())? { break st; }
            progress.got.store(std::fs::metadata(out).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(20));
        };
        if !st.success() { return Err("the server refused or the connection broke".into()); }
        let bytes = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
        return Ok(Outcome { bytes, fetched: bytes, secs: t0.elapsed().as_secs_f64(), per_route: vec![bytes], raced: 0 });
    };
    file.set_len(size).map_err(|e| format!("not enough disk space? {e}"))?;
    // One big piece per connection to start; finished connections split the biggest remaining
    // piece in half and take the back half (few curl launches, perfect balance).
    let piece = size.div_ceil(conns as u64).max(MIN_SPLIT);
    let mut pieces = Vec::new();
    let mut s = 0;
    while s < size { let e = (s + piece).min(size) - 1; pieces.push(Piece { pos: s, end: e, attempts: Vec::new() }); s = e + 1; }
    let routes = vias.len().max(1);
    let st = State { pieces: Mutex::new(pieces), file: Mutex::new(file), size, progress, failed: AtomicBool::new(false), per_route: (0..routes).map(|_| AtomicU64::new(0)).collect(), raced: AtomicU64::new(0), working: AtomicU64::new(conns as u64) };
    std::thread::scope(|sc| {
        for w in 0..conns {
            let (st, url, route) = (&st, p.url.as_str(), w % routes);
            let via = vias.get(route).cloned().flatten();
            sc.spawn(move || worker(st, url, via.as_deref(), route));
        }
        while !quiet && !st.failed.load(Ordering::Relaxed) && progress.got.load(Ordering::Relaxed) < size {
            std::thread::sleep(Duration::from_millis(200));
            let got = progress.got.load(Ordering::Relaxed);
            eprint!("\r  {:>6.1} / {:.1} MB  {:>6.1} Mbit/s   ", got as f64 / 1e6, size as f64 / 1e6, got as f64 * 8.0 / t0.elapsed().as_secs_f64() / 1e6);
        }
    });
    if !quiet { eprintln!(); }
    if st.failed.load(Ordering::Relaxed) || !st.pieces.lock().unwrap().iter().all(Piece::done) { return Err("the connection kept breaking, or the disk is full".into()); }
    Ok(Outcome { bytes: size, fetched: size, secs: t0.elapsed().as_secs_f64(), per_route: st.per_route.iter().map(|x| x.load(Ordering::Relaxed)).collect(), raced: st.raced.load(Ordering::Relaxed) as u32 })
}

/// Take the next piece. When none is free, split the piece with the most left to do and take its
/// back half; when what's left is too small to split, race it.
fn next_piece(st: &State) -> Option<(usize, u64, u64, Arc<Mutex<Option<Child>>>)> {
    let mut ps = st.pieces.lock().unwrap();
    let biggest = |ps: &[Piece], n: usize| ps.iter().enumerate().filter(|(_, p)| !p.done() && p.attempts.len() == n).max_by_key(|(_, p)| p.left()).map(|(i, p)| (i, p.left()));
    let pick = match (biggest(&ps, 0), biggest(&ps, 1)) {
        (Some((i, _)), _) => i,
        (None, Some((i, left))) if left >= 2 * MIN_SPLIT => {
            let (mid, end) = (ps[i].pos + left / 2, ps[i].end);
            ps[i].end = mid - 1;
            ps.push(Piece { pos: mid, end, attempts: Vec::new() });
            ps.len() - 1
        }
        (None, Some((i, _))) => { st.raced.fetch_add(1, Ordering::Relaxed); i }
        (None, None) => return None,
    };
    let slot = Arc::new(Mutex::new(None));
    ps[pick].attempts.push(slot.clone());
    Some((pick, ps[pick].pos, ps[pick].end, slot))
}

/// One connection's life. Servers may allow fewer connections than we'd like: one that keeps
/// being refused drops out and leaves its piece to the others; only the last one gives up.
fn worker(st: &State, url: &str, via: Option<&str>, route: usize) {
    // (`work` counts itself out when it drops out early.)
    if work(st, url, via, route) { st.working.fetch_sub(1, Ordering::Relaxed); }
}

fn work(st: &State, url: &str, via: Option<&str>, route: usize) -> bool {
    let mut tries = 0u32;
    while !st.failed.load(Ordering::Relaxed) {
        let Some((i, a, b, slot)) = next_piece(st) else { return true };
        let mut c = Command::new(curl());
        // -i: headers come first, so a server that ignores the range is noticed, not trusted.
        c.args(["-sS", "-i", "--fail", "--connect-timeout", "10", "--speed-limit", "1", "--speed-time", STALL_SECS, "-r", &format!("{a}-{b}")]);
        if let Some(v) = via { c.args(["--interface", v]); }
        let Ok(mut child) = c.arg(url).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else { st.failed.store(true, Ordering::Relaxed); return true };
        let stdout = child.stdout.take().unwrap();
        *slot.lock().unwrap() = Some(child);
        let moved = receive(st, stdout, i, a, route);
        let child = slot.lock().unwrap().take();
        if let Some(mut ch) = child { let _ = ch.kill(); let _ = ch.wait(); }
        let mut ps = st.pieces.lock().unwrap();
        ps[i].attempts.retain(|s| !Arc::ptr_eq(s, &slot));
        if ps[i].done() { continue; }
        // Broken off: whatever arrived is kept, and the piece goes on from there.
        drop(ps);
        tries = if moved { 0 } else { tries + 1 };
        if tries >= 3 {
            if st.working.fetch_sub(1, Ordering::Relaxed) > 1 { return false; }
            st.working.fetch_add(1, Ordering::Relaxed); // the last one standing keeps trying
        }
        if tries >= 8 { st.failed.store(true, Ordering::Relaxed); return true; }
        std::thread::sleep(Duration::from_millis((100 << tries).min(3000)));
    }
    true
}

/// Copy one response into place. Returns whether it brought anything new.
fn receive(st: &State, stdout: impl Read, i: usize, a: u64, route: usize) -> bool {
    let mut r = std::io::BufReader::with_capacity(64 * 1024, stdout);
    if !range_starts_at(&mut r, a, st.size) { return false; }
    let (mut at, mut moved) = (a, false);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match r.read(&mut chunk) { Ok(n) if n > 0 => n as u64, _ => return moved };
        let mut ps = st.pieces.lock().unwrap();
        let (pos, end) = (ps[i].pos, ps[i].end); // the end may have moved: the back half was split off
        let upto = (at + n).min(end + 1);
        if upto > pos {
            let mut f = st.file.lock().unwrap();
            if f.seek(SeekFrom::Start(pos)).and_then(|_| f.write_all(&chunk[(pos - at) as usize..(upto - at) as usize])).is_err() { st.failed.store(true, Ordering::Relaxed); return moved; }
            ps[i].pos = upto;
            moved = true;
            st.progress.got.fetch_add(upto - pos, Ordering::Relaxed);
            st.per_route[route].fetch_add(upto - pos, Ordering::Relaxed);
        }
        at += n;
        if ps[i].done() {
            // Stop the losing racer, if any.
            for s in &ps[i].attempts { if let Some(ch) = s.lock().unwrap().as_mut() { let _ = ch.kill(); } }
            return moved;
        }
    }
}

/// Read the response head: only a 206 for exactly our offset of the same-sized file will do.
fn range_starts_at(r: &mut impl std::io::BufRead, a: u64, size: u64) -> bool {
    loop {
        let (mut status, mut range) = (String::new(), String::new());
        if r.read_line(&mut status).unwrap_or(0) == 0 { return false; }
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).unwrap_or(0) == 0 { return false; }
            if h.trim().is_empty() { break; }
            if let Some((k, v)) = h.split_once(':') { if k.eq_ignore_ascii_case("content-range") { range = v.trim().to_string(); } }
        }
        match status.split_whitespace().nth(1) {
            Some(s) if s.starts_with('1') => continue, // "100 Continue" and friends
            Some("206") => return range.starts_with(&format!("bytes {a}-")) && range.ends_with(&format!("/{size}")),
            _ => return false,
        }
    }
}

/// A safe file name from a link.
pub fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("").splitn(4, '/').nth(3).unwrap_or("");
    let name: String = path.rsplit('/').next().unwrap_or("").replace("%20", " ").chars().filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c)).collect();
    let name = name.trim_matches(['.', ' ']).to_string();
    if name.is_empty() { "download.bin".into() } else { name }
}

pub fn run(a: &Args) -> Result<(), String> {
    let url = a.pos.get(1).ok_or("usage: undertow get URL [-o FILE] [--conns 8] [--via IP1,IP2] [--compare]")?.clone();
    let out = a.get("o").or(a.get("out")).map(|s| s.to_string()).unwrap_or_else(|| file_name(&url));
    let conns = a.float("conns", 8.0)? as usize;
    let vias: Vec<Option<String>> = match a.get("via") { Some(v) => v.split(',').map(|x| Some(x.trim().to_string())).collect(), None => vec![None] };
    if a.has("compare") {
        eprintln!("1 connection (what a browser does):");
        let one = download(&url, &out, 1, &vias[..1], false)?;
        eprintln!("  {:.1} MB in {:.1} s = {:.1} Mbit/s", one.bytes as f64 / 1e6, one.secs, one.bytes as f64 * 8.0 / one.secs / 1e6);
        eprintln!("{conns} connections over {} route(s):", vias.len());
        let many = download(&url, &out, conns, &vias, false)?;
        eprintln!("  {:.1} MB in {:.1} s = {:.1} Mbit/s  -> {:.1}x", many.bytes as f64 / 1e6, many.secs, many.bytes as f64 * 8.0 / many.secs / 1e6, one.secs / many.secs);
        return Ok(());
    }
    let r = download(&url, &out, conns, &vias, false)?;
    if r.fetched < r.bytes {
        println!("{out}: {:.1} MB, but only {:.2} MB had to be downloaded ({:.0}x less): the rest came from the version you already had.\nReady in {:.1} s, as if your line ran at {:.0} Mbit/s", r.bytes as f64 / 1e6, r.fetched as f64 / 1e6, r.bytes as f64 / r.fetched as f64, r.secs, r.bytes as f64 * 8e-6 / r.secs.max(1e-6));
        return Ok(());
    }
    println!("{out}: {:.1} MB in {:.1} s = {:.1} Mbit/s ({conns} connections{}{})", r.bytes as f64 / 1e6, r.secs, r.bytes as f64 * 8.0 / r.secs.max(1e-6) / 1e6,
        if r.per_route.len() > 1 { format!(", split {}", r.per_route.iter().map(|b| format!("{:.0}%", *b as f64 * 100.0 / r.bytes.max(1) as f64)).collect::<Vec<_>>().join("/")) } else { String::new() },
        if r.raced > 0 { format!(", {} slow pieces raced", r.raced) } else { String::new() });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpListener};

    /// HTTP server with Range support. Each connection is capped at `per_conn_bps` (what loss
    /// does to a single TCP connection, or what many servers enforce per connection). If
    /// `stall_once` is set, the first request for that byte offset hangs (a stuck connection).
    fn server(data: Arc<Vec<u8>>, per_conn_bps: f64, stall_once: Option<u64>) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        let stalled = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || for c in l.incoming() {
            let Ok(mut c) = c else { continue };
            let (data, stalled) = (data.clone(), stalled.clone());
            std::thread::spawn(move || {
                let mut req = Vec::new();
                let mut b = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") { match c.read(&mut b) { Ok(0) | Err(_) => return, Ok(n) => req.extend_from_slice(&b[..n]) } }
                let r = String::from_utf8_lossy(&req).to_string();
                let range = r.lines().find_map(|l| l.strip_prefix("Range: bytes=").or(l.strip_prefix("range: bytes="))).and_then(|v| { let (s, e) = v.trim().split_once('-')?; Some((s.parse::<u64>().ok()?, e.parse::<u64>().ok()?)) });
                let n = data.len() as u64;
                let (s, e, head) = match range {
                    Some((s, e)) => { let e = e.min(n - 1); (s, e, format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{e}/{n}\r\nContent-Length: {}\r\n\r\n", e - s + 1)) }
                    None => (0, n - 1, format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n")),
                };
                if c.write_all(head.as_bytes()).is_err() { return; }
                if stall_once == Some(s) && e > s && !stalled.swap(true, Ordering::Relaxed) { std::thread::sleep(Duration::from_secs(30)); return; }
                let t0 = Instant::now();
                let mut sent = 0usize;
                for part in data[s as usize..=e as usize].chunks(16 * 1024) {
                    if c.write_all(part).is_err() { return; }
                    sent += part.len();
                    let due = Duration::from_secs_f64(sent as f64 * 8.0 / per_conn_bps);
                    if let Some(w) = due.checked_sub(t0.elapsed()) { std::thread::sleep(w); }
                }
            });
        });
        a
    }

    fn file_data(n: usize) -> Arc<Vec<u8>> { Arc::new((0..n).map(|i| (i as u32).wrapping_mul(2654435761).to_be_bytes()[0]).collect()) }

    #[test]
    fn many_connections_beat_a_per_connection_cap() {
        let data = file_data(6_000_000);
        let at = server(data.clone(), 8e6, None);
        let url = format!("http://{at}/file.bin");
        let dir = std::env::temp_dir();
        let (f1, f8) = (dir.join("ut_get_1.bin"), dir.join("ut_get_8.bin"));
        let one = download(&url, f1.to_str().unwrap(), 1, &[None], true).unwrap();
        let many = download(&url, f8.to_str().unwrap(), 8, &[None, Some("127.0.0.1".into())], true).unwrap();
        assert_eq!(std::fs::read(&f1).unwrap(), *data);
        assert_eq!(std::fs::read(&f8).unwrap(), *data);
        println!("6 MB, 8 Mbit/s cap per connection: 1 connection {:.2} s, 8 connections over 2 routes {:.2} s ({:.1}x), split {:?}", one.secs, many.secs, one.secs / many.secs, many.per_route);
        assert!(one.secs / many.secs > 4.0, "expected a big speed-up");
        assert!(many.per_route.iter().all(|&b| b > 0), "both routes should carry pieces");
        let _ = std::fs::remove_file(f1); let _ = std::fs::remove_file(f8);
    }

    #[test]
    fn a_stuck_connection_is_raced_not_waited_for() {
        let data = file_data(3_000_000);
        let at = server(data.clone(), 40e6, Some(0)); // the very first piece hangs for 30 s
        let f = std::env::temp_dir().join("ut_get_stall.bin");
        let r = download(&format!("http://{at}/x"), f.to_str().unwrap(), 4, &[None], true).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), *data);
        assert!(r.secs < 10.0 && r.raced > 0, "endgame should race the stuck piece ({:.1} s, raced {})", r.secs, r.raced);
        let _ = std::fs::remove_file(f);
    }

    #[test]
    fn probe_parsing() {
        let p = parse_probe("HTTP/1.1 302 Found\r\nLocation: x\r\n\r\nHTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/12345\r\n\r\n\nUNDERTOW-URL:http://cdn/x\n", "http://a/x");
        assert_eq!(p, Probe { size: Some(12345), ranges: true, url: "http://cdn/x".into() });
        let p = parse_probe("HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n", "u");
        assert_eq!((p.size, p.ranges), (Some(99), false));
    }

    /// A server that breaks off early and sometimes ignores the range must not corrupt the file.
    #[test]
    fn broken_and_lying_servers_do_not_corrupt_the_file() {
        let data = file_data(3_000_000);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let d = data.clone();
        std::thread::spawn(move || for (k, c) in l.incoming().flatten().enumerate() {
            let d = d.clone();
            let mut c = c;
            std::thread::spawn(move || {
                let mut req = Vec::new();
                let mut b = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") { match c.read(&mut b) { Ok(0) | Err(_) => return, Ok(n) => req.extend_from_slice(&b[..n]) } }
                let r = String::from_utf8_lossy(&req).to_string();
                let (s, e) = r.lines().find_map(|l| l.strip_prefix("Range: bytes=")).and_then(|v| v.trim().split_once('-')).map(|(s, e)| (s.parse::<usize>().unwrap(), e.parse::<usize>().unwrap())).unwrap();
                if k % 5 == 3 { let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", d.len()); let _ = c.write_all(&d); return; } // ignores the range
                let _ = write!(c, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\n\r\n", d.len(), e - s + 1);
                let _ = c.write_all(&d[s..=e.min(s + 200_000)]); // and hangs up after 200 KB
            });
        });
        let f = std::env::temp_dir().join("ut_get_broken.bin");
        download(&format!("http://{at}/x"), f.to_str().unwrap(), 4, &[None], true).unwrap();
        assert!(std::fs::read(&f).unwrap() == *data);
        let _ = std::fs::remove_file(f);
        assert_eq!(file_name("https://a.com/x/My%20File.zip?k=/../b"), "My File.zip");
        assert_eq!(file_name("https://a.com"), "download.bin");
        assert_eq!(file_name("https://a.com/..%5C/..\\evil"), "evil");
    }
}
