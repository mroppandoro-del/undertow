//! A tiny std-only HTTP server for the demo: GET / (page), GET /events (SSE), POST /control.
//! Binds 127.0.0.1 only.
use crate::demo::Demo;
use ut_core::clock::now_us;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const PAGE: &str = include_str!("../assets/dash.html");

struct Shared { demo: Mutex<Demo>, latest: Mutex<(u64, String)>, cv: Condvar, t0: u64 }

pub fn serve(port: u16) -> Result<(), String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("127.0.0.1:{port}: {e}"))?;
    let t0 = now_us();
    let sh = Arc::new(Shared { demo: Mutex::new(Demo::new(0)), latest: Mutex::new((0, String::new())), cv: Condvar::new(), t0 });
    let tick = sh.clone();
    std::thread::spawn(move || loop {
        let now = now_us() - tick.t0;
        let json = { let mut d = tick.demo.lock().unwrap(); d.tick(now); d.json(now) };
        { let mut l = tick.latest.lock().unwrap(); l.0 += 1; l.1 = json; }
        tick.cv.notify_all();
        std::thread::sleep(Duration::from_millis(50));
    });
    println!("Undertow demo: open http://127.0.0.1:{port}/  (Ctrl+C to stop)");
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let sh = sh.clone();
        std::thread::spawn(move || { let _ = handle(stream, &sh); });
    }
    Ok(())
}

fn handle(mut stream: TcpStream, sh: &Shared) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut r = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" { break; }
        if let Some((k, v)) = h.split_once(':') { if k.eq_ignore_ascii_case("content-length") { len = v.trim().parse().unwrap_or(0).min(65536); } }
    }
    let path = path.split('?').next().unwrap_or("");
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", PAGE.len())?;
            stream.write_all(PAGE.as_bytes())
        }
        ("GET", "/events") => {
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n")?;
            let mut seen = 0u64;
            loop {
                let msg = {
                    let mut l = sh.latest.lock().unwrap();
                    while l.0 == seen { l = sh.cv.wait_timeout(l, Duration::from_secs(2)).unwrap().0; }
                    seen = l.0;
                    format!("data: {}\n\n", l.1)
                };
                stream.write_all(msg.as_bytes())?; // returns Err when the browser goes away
                stream.flush()?;
            }
        }
        ("POST", "/control") => {
            let mut body = vec![0u8; len];
            r.read_exact(&mut body)?;
            let body = String::from_utf8_lossy(&body);
            sh.demo.lock().unwrap().control(&body, now_us() - sh.t0);
            stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
        }
        _ => stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found"),
    }
}
