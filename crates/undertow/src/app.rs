//! The app: what happens when you just open Undertow. It starts the proxy, switches the
//! computer's automatic proxy setting to it, and opens a small page with live numbers and an
//! off switch. Closing it puts the setting back, and so does a crash: a tiny helper process
//! waits on a pipe for this one to end, however it ends, and cleans up.

use crate::{autoproxy, compare, get, wifi};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ut_tunnel::Hub;

const PAGE: &str = include_str!("../assets/app.html");
const PORTS: usize = 4;

#[derive(Default, Clone)]
struct Download { name: String, progress: Arc<get::Progress>, state: String }

struct App {
    hub: Arc<Hub>,
    ports: Vec<u16>,
    host: String,
    token: String,
    pac_url: String,
    on: Mutex<bool>,
    note: Mutex<String>,
    download: Mutex<Option<Download>>,
    wifi: Mutex<String>,
    test: Arc<Mutex<compare::Test>>,
    guard: Mutex<Option<Child>>,
}

fn data_dir() -> PathBuf {
    let v = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let base = if cfg!(windows) { v("LOCALAPPDATA") } else if cfg!(target_os = "macos") { v("HOME").map(|h| h.join("Library/Application Support")) } else { v("HOME").map(|h| h.join(".config")) };
    base.unwrap_or_else(std::env::temp_dir).join("Undertow")
}

/// An unguessable token (std's hasher keys come from the OS's random source).
fn token() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..2).map(|_| format!("{:016x}", std::collections::hash_map::RandomState::new().build_hasher().finish())).collect()
}

/// Ports: a preferred one so the address stays the same between runs, else any free one.
fn listen(preferred: u16) -> Result<TcpListener, String> {
    TcpListener::bind(("127.0.0.1", preferred)).or_else(|_| TcpListener::bind(("127.0.0.1", 0))).map_err(|e| format!("cannot open a local port: {e}"))
}

fn open_page(url: &str) {
    let _ = if cfg!(windows) { Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn() }
        else if cfg!(target_os = "macos") { Command::new("open").arg(url).spawn() }
        else { Command::new("xdg-open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn() };
}

/// `undertow guard URL`: wait for the app to end (its end of our stdin closes), then clean up.
pub fn guard(url: &str) -> Result<(), String> {
    let mut b = [0u8; 64];
    while matches!(std::io::stdin().read(&mut b), Ok(n) if n > 0) {}
    autoproxy::off(Some(url))
}

fn start_guard(url: &str) -> Result<Child, String> {
    let mut c = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    c.args(["guard", url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    // Its own console / process group, so closing our window doesn't take it down with us.
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000 | 0x0000_0200); }
    #[cfg(unix)]
    { use std::os::unix::process::CommandExt; c.process_group(0); }
    c.spawn().map_err(|e| format!("starting the clean-up helper: {e}"))
}

impl App {
    fn switch(&self, on: bool) {
        let mut state = self.on.lock().unwrap();
        let r = if on {
            // No clean-up helper, no switching on: a crash must never leave a mess.
            let mut g = self.guard.lock().unwrap();
            if g.is_none() { match start_guard(&self.pac_url) { Ok(c) => *g = Some(c), Err(e) => { *self.note.lock().unwrap() = e; return; } } }
            autoproxy::on(&self.pac_url)
        } else { autoproxy::off(Some(&self.pac_url)) };
        *state = autoproxy::is_on(&self.pac_url);
        *self.note.lock().unwrap() = r.err().unwrap_or_default();
    }

    fn json(&self) -> String {
        let (down, up) = self.hub.shield.totals();
        let (limit, lag, quiet) = self.hub.shield.status();
        let dl = self.download.lock().unwrap().clone();
        let dl = dl.map_or("null".into(), |d| format!(r#"{{"name":{},"got":{},"total":{},"state":{}}}"#, js(&d.name), d.progress.got.load(Relaxed), d.progress.total.load(Relaxed), js(&d.state)));
        format!(r#"{{"on":{},"note":{},"down":{down},"up":{up},"opened":{},"active":{},"rescued":{},"raced":{},"prewarmed":{},"limit":{limit},"lag":{lag:.0},"quiet":{quiet:.0},"download":{dl},"wifi":{},"test":{}}}"#,
            *self.on.lock().unwrap(), js(&self.note.lock().unwrap()), self.hub.opened.load(Relaxed), self.hub.active.load(Relaxed), self.hub.rescued.load(Relaxed), self.hub.raced.load(Relaxed), self.hub.prewarmed.load(Relaxed), js(&self.wifi.lock().unwrap()), test_json(&self.test.lock().unwrap()))
    }

    fn start_download(self: &Arc<Self>, url: String) -> Result<(), String> {
        if !(url.starts_with("https://") || url.starts_with("http://")) { return Err("Paste a link that starts with http:// or https://".into()); }
        let mut slot = self.download.lock().unwrap();
        if slot.as_ref().is_some_and(|d| d.state == "running") { return Err("One download at a time, please".into()); }
        let dir = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| PathBuf::from(h).join("Downloads")).filter(|d| d.is_dir()).unwrap_or_else(|| ".".into());
        let path = free_name(&dir, &get::file_name(&url));
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let d = Download { name, progress: Default::default(), state: "running".into() };
        let progress = d.progress.clone();
        *slot = Some(d);
        let app = self.clone();
        std::thread::spawn(move || {
            let r = get::download_with(&url, &path.to_string_lossy(), 8, &[None], true, &progress);
            if let Some(d) = app.download.lock().unwrap().as_mut() {
                d.state = match r {
                    Ok(o) if o.fetched < o.bytes => format!("Saved in Downloads: {:.0} MB, but only {:.1} MB had to be downloaded. The rest came from the version you already had. Ready in {:.1} s, as if your line ran at {:.0} Mbit/s", o.bytes as f64 / 1e6, o.fetched as f64 / 1e6, o.secs, o.bytes as f64 * 8e-6 / o.secs.max(0.01)),
                    Ok(o) => format!("Saved in Downloads: {:.0} MB in {:.0} s ({:.0} Mbit/s)", o.bytes as f64 / 1e6, o.secs, o.bytes as f64 * 8e-6 / o.secs.max(0.01)), Err(e) => format!("Didn't work: {e}") };
            }
        });
        Ok(())
    }

    fn start_wifi(self: &Arc<Self>) {
        { let mut w = self.wifi.lock().unwrap(); if w.as_str() == "running" { return; } *w = "running".into(); }
        let app = self.clone();
        std::thread::spawn(move || { let r = wifi::check_router(10.0).unwrap_or_else(|e| e); *app.wifi.lock().unwrap() = r; });
    }

    fn start_test(self: &Arc<Self>) {
        {
            let mut t = self.test.lock().unwrap();
            if !t.pairs.is_empty() && t.verdict.is_none() { return; } // already running
            *t = compare::Test { pairs: vec![[None; 2]], verdict: None };
        }
        let app = self.clone();
        std::thread::spawn(move || if let Err(e) = compare::run_into(&app.hub, &app.test) {
            app.test.lock().unwrap().verdict = Some(compare::Verdict { kind: "none", title: "The test didn't work".into(), text: e });
        });
    }

    fn stop(&self) -> ! {
        self.switch(false);
        let _ = std::fs::remove_file(data_dir().join("running.txt"));
        std::process::exit(0)
    }

    fn handle(self: &Arc<Self>, mut s: TcpStream) -> std::io::Result<()> {
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut r = BufReader::new(s.try_clone()?.take(128 * 1024));
        let mut line = String::new();
        r.read_line(&mut line)?;
        let (mut host, mut tok, mut len) = (String::new(), String::new(), 0usize);
        loop {
            let mut h = String::new();
            if r.read_line(&mut h)? == 0 || h.trim().is_empty() { break; }
            if let Some((k, v)) = h.split_once(':') {
                match k.to_ascii_lowercase().as_str() { "host" => host = v.trim().into(), "x-undertow" => tok = v.trim().into(), "content-length" => len = v.trim().parse().unwrap_or(0).min(8192), _ => {} }
            }
        }
        let mut p = line.split_whitespace();
        let (method, uri) = (p.next().unwrap_or(""), p.next().unwrap_or(""));
        let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
        // Web pages must not be able to drive this: only our own address, only with the token.
        if host != self.host { return reply(&mut s, "403 Forbidden", "text/plain", "wrong address"); }
        if (method, path) == ("GET", autoproxy::PAC_PATH) { return reply(&mut s, "200 OK", "application/x-ns-proxy-autoconfig", &autoproxy::pac(&self.ports)); }
        if (method, path) == ("GET", "/") {
            return if query == format!("t={}", self.token) { reply(&mut s, "200 OK", "text/html; charset=utf-8", PAGE) } else { reply(&mut s, "403 Forbidden", "text/plain", "Open Undertow again to get here.") };
        }
        if tok != self.token { return reply(&mut s, "403 Forbidden", "text/plain", "no"); }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body)?;
        match (method, path) {
            ("GET", "/state") => reply(&mut s, "200 OK", "application/json", &self.json()),
            ("POST", "/on") => { self.switch(true); reply(&mut s, "200 OK", "application/json", &self.json()) }
            ("POST", "/off") => { self.switch(false); reply(&mut s, "200 OK", "application/json", &self.json()) }
            ("POST", "/get") => match self.start_download(String::from_utf8_lossy(&body).trim().to_string()) { Ok(()) => reply(&mut s, "200 OK", "text/plain", ""), Err(e) => reply(&mut s, "400 Bad Request", "text/plain", &e) },
            ("POST", "/wifi") => { self.start_wifi(); reply(&mut s, "200 OK", "text/plain", "") }
            ("POST", "/test") => { self.start_test(); reply(&mut s, "200 OK", "text/plain", "") }
            ("POST", "/quit") => { let _ = reply(&mut s, "200 OK", "text/plain", ""); self.stop() }
            _ => reply(&mut s, "404 Not Found", "text/plain", "not found"),
        }
    }
}

/// `null`, or the pairs so far (milliseconds, -1 while waiting) and the verdict once there is one.
fn test_json(t: &compare::Test) -> String {
    if t.pairs.is_empty() { return "null".into(); }
    let side = |k: usize| t.pairs.iter().map(|p| p[k].map_or("-1".into(), |m| format!("{m:.0}"))).collect::<Vec<_>>().join(",");
    let v = t.verdict.as_ref().map_or("null".into(), |v| format!(r#"{{"kind":{},"title":{},"text":{}}}"#, js(v.kind), js(&v.title), js(&v.text)));
    format!(r#"{{"without":[{}],"with":[{}],"verdict":{v}}}"#, side(0), side(1))
}

fn reply(s: &mut TcpStream, status: &str, kind: &str, body: &str) -> std::io::Result<()> {
    write!(s, "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n{body}", body.len())
}

fn js(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() { match c { '"' => o.push_str("\\\""), '\\' => o.push_str("\\\\"), '\n' => o.push_str("\\n"), c if (c as u32) < 32 => o.push(' '), c => o.push(c) } }
    o + "\""
}

/// `dir/name`, or `dir/name (2)`... if that is taken: never overwrites anything.
fn free_name(dir: &std::path::Path, name: &str) -> PathBuf {
    let (stem, ext) = match name.rsplit_once('.') { Some((s, e)) if !s.is_empty() => (s, format!(".{e}")), _ => (name, String::new()) };
    (1..).map(|i| dir.join(if i == 1 { name.to_string() } else { format!("{stem} ({i}){ext}") })).find(|p| !p.exists()).unwrap()
}

/// Is an Undertow already running? Its page address, if so.
fn already_running() -> Option<String> {
    let url = std::fs::read_to_string(data_dir().join("running.txt")).ok()?.trim().to_string();
    let (host, tok) = url.strip_prefix("http://")?.split_once("/?t=")?;
    let mut s = TcpStream::connect_timeout(&host.parse::<SocketAddr>().ok()?, Duration::from_millis(500)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(s, "GET /state HTTP/1.1\r\nHost: {host}\r\nX-Undertow: {tok}\r\n\r\n").ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    out.starts_with("HTTP/1.1 200").then_some(url)
}

pub fn start(open: bool) -> Result<(), String> {
    if let Some(url) = already_running() {
        println!("Undertow is already running: {url}");
        if open { open_page(&url); }
        return Ok(());
    }
    let proxies: Vec<TcpListener> = (0..PORTS as u16).map(|i| listen(10_810 + i)).collect::<Result<_, _>>()?;
    let ports: Vec<u16> = proxies.iter().filter_map(|l| l.local_addr().ok()).map(|a| a.port()).collect();
    let control = listen(10_800)?;
    let host = control.local_addr().map_err(|e| e.to_string())?.to_string();
    std::thread::spawn(|| if let Some(ip) = wifi::default_gateway() { ut_tunnel::dns::use_router(ip); });
    let hub = Hub::new(true, true);
    let token = token();
    let app = Arc::new(App {
        pac_url: format!("http://{host}{}?{}", autoproxy::PAC_PATH, &token[..8]),
        hub: hub.clone(), ports, host: host.clone(), token: token.clone(),
        on: Mutex::new(false), note: Mutex::default(), download: Mutex::default(), wifi: Mutex::default(), test: Default::default(), guard: Mutex::default(),
    });
    std::thread::spawn(move || ut_tunnel::run_local_on(proxies, hub));
    let a2 = app.clone();
    let server = std::thread::spawn(move || for c in control.incoming().flatten() { let a = a2.clone(); std::thread::spawn(move || { let _ = a.handle(c); }); });
    let url = format!("http://{host}/?t={token}");
    let _ = std::fs::create_dir_all(data_dir());
    write_private(&data_dir().join("running.txt"), &url);
    app.switch(true);
    let note = app.note.lock().unwrap().clone();
    if note.is_empty() { println!("\n  Undertow is ON. Your internet now runs through it.\n\n  Keep this window open. Close it to switch Undertow off.\n  Page: {url}\n"); }
    else { println!("\n  Undertow is running, but not switched on: {note}\n  Page: {url}\n"); }
    if open { open_page(&url); }
    let _ = server.join();
    Ok(())
}

/// The page address holds the token, so other users of the computer shouldn't read it.
fn write_private(p: &std::path::Path, text: &str) {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; o.mode(0o600); }
    if let Ok(mut f) = o.open(p) { let _ = f.write_all(text.as_bytes()); }
}

/// For `undertow stop`: ask the running app to switch off and close.
pub fn stop() -> Result<(), String> {
    let Some(url) = already_running() else { autoproxy::off(None)?; println!("Undertow isn't running."); return Ok(()); };
    let (host, tok) = url.trim_start_matches("http://").split_once("/?t=").unwrap();
    let mut s = TcpStream::connect(host).map_err(|e| e.to_string())?;
    write!(s, "POST /quit HTTP/1.1\r\nHost: {host}\r\nX-Undertow: {tok}\r\nContent-Length: 0\r\n\r\n").map_err(|e| e.to_string())?;
    let t = Instant::now();
    while already_running().is_some() && t.elapsed() < Duration::from_secs(5) { std::thread::sleep(Duration::from_millis(100)); }
    println!("Undertow is off.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_never_overwrite_and_json_is_safe() {
        let d = std::env::temp_dir().join(format!("ut_names_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.zip"), "x").unwrap();
        assert_eq!(free_name(&d, "a.zip"), d.join("a (2).zip"));
        assert_eq!(free_name(&d, "b"), d.join("b"));
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(js("a\"b\\\n\u{1}"), "\"a\\\"b\\\\\\n \"");
        assert_ne!(token(), token());
    }
}
