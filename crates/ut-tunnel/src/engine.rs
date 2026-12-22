//! The tunnel engine: many byte streams, each carried by a pair of fountain streams (one per
//! direction), inside encrypted sessions, over one or more UDP paths.
//!
//! Envelope on every UDP packet: `session u64 | dir u8 | counter u64 | ciphertext | tag 16`.
//! The inner packet (an ut-core packet) is encrypted with ChaCha20-Poly1305 under a per-session
//! key derived from the shared secret; the 17-byte envelope header is authenticated too. A
//! 1024-packet sliding window rejects replays. Sessions, not addresses, identify a client, so a
//! client may use several paths (network adapters) at once; the inner header's path byte says
//! which path a packet took.
//!
//! Stream ids: a connection gets an even `base`. Client→server data uses `base`, server→client
//! uses `base + 1`. Inside a stream, symbols carry records `len u16 | bytes`; len 0 = padding.
//! The first record client→server is the target "host:port"; the first record back is the status.

use crate::{aead, auth, game};
use ut_core::clock::now_us;
use ut_core::wire::{Feedback, Header, PacketType};
use ut_net::multipath::{stamp_path, PathScheduler};
use ut_net::{CcKind, Config, Mode, Receiver, Sender, TxKind};
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

pub const SYM: usize = 1200;
const MAX_REC: usize = SYM - 2;
const IDLE_TIMEOUT_US: u64 = 120_000_000;
const LINGER_US: u64 = 10_000_000;
const ENV_HDR: usize = 17;
/// Readers pause when this many bytes wait in a stream's outbound queue.
pub const MAX_QUEUED: usize = 4 << 20;

/// What the pump delivers to a connection's application side.
pub enum AppEv { Data(Vec<u8>), Eof }

/// Commands from application threads to the pump. `sess` identifies the session (the client
/// has exactly one).
pub enum Cmd {
    /// Client: open a stream with first record `first`.
    Open { base: u16, first: Vec<u8>, to_app: mpsc::Sender<AppEv>, queued: Arc<AtomicUsize> },
    /// Server: the egress connection for a stream is ready (ok) or failed.
    Attach { sess: u64, base: u16, ok: bool, to_app: Option<mpsc::Sender<AppEv>>, queued: Arc<AtomicUsize> },
    Data { sess: u64, base: u16, bytes: Vec<u8> },
    Eof { sess: u64, base: u16 },
    /// Client: a SOCKS UDP association (game mode); `sock` is the local relay socket the app uses.
    Associate { flow: u16, sock: UdpSocket },
    /// Client: the association's control connection closed.
    Dissociate { flow: u16 },
}

/// One game-mode flow: datagram state plus the local socket (client: the app's relay socket;
/// server: the socket talking to game servers on the internet).
struct GameFlow {
    flow: game::Flow,
    sock: UdpSocket,
    app_addr: Option<SocketAddr>,
    resolved: HashMap<Vec<u8>, SocketAddr>,
}

/// Server hook: called with (session, base, target) when a new stream's first record arrives.
pub type OnTarget = Box<dyn FnMut(u64, u16, String) + Send>;

/// Derive the 32-byte key of a session from the shared secret.
pub fn session_key(secret: &[u8], session: u64) -> [u8; 32] {
    let master = auth::sha256(&[b"undertow master v2|".as_slice(), secret].concat());
    auth::hmac_sha256(&master, &[b"session|", &session.to_be_bytes()])
}

/// Sliding-window replay protection (1024 packets).
struct Replay { top: u64, bits: [u64; 16], any: bool }
impl Replay {
    fn new() -> Self { Replay { top: 0, bits: [0; 16], any: false } }
    fn bit(&mut self, c: u64) -> (usize, u64) { let i = (c % 1024) as usize; (i / 64, 1u64 << (i % 64)) }
    /// Accept `c` if it is new and not older than the window.
    fn check_and_set(&mut self, c: u64) -> bool {
        if self.any && c + 1024 <= self.top { return false; }
        if !self.any || c > self.top {
            let start = if self.any { self.top + 1 } else { c };
            for x in start.max(c.saturating_sub(1023))..=c { let (w, m) = self.bit(x); self.bits[w] &= !m; }
            self.top = c;
            self.any = true;
        }
        let (w, m) = self.bit(c);
        if self.bits[w] & m != 0 { return false; }
        self.bits[w] |= m;
        true
    }
}

struct Stream {
    tx: Sender,
    rx: Receiver,
    sched: PathScheduler,
    pending: Vec<u8>,
    outq: VecDeque<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    to_app: Option<mpsc::Sender<AppEv>>,
    inbox: Vec<AppEv>,
    got_first: bool,
    eof_requested: bool,
    eof_delivered: bool,
    last_active: u64,
    closed_at: Option<u64>,
}

fn cfg(id: u16) -> Config {
    Config { mode: Mode::Fountain, cc: CcKind::Model, symbol_size: SYM, initial_rate_bps: 10_000_000, stream_id: id, ..Default::default() }
}

impl Stream {
    fn new(out_id: u16, in_id: u16, now: u64, npaths: usize, queued: Arc<AtomicUsize>) -> Stream {
        Stream { tx: Sender::new(cfg(out_id), now), rx: Receiver::new(cfg(in_id), now), sched: PathScheduler::new(npaths.max(1), now),
            pending: Vec::with_capacity(SYM), outq: VecDeque::new(), queued, to_app: None, inbox: Vec::new(), got_first: false,
            eof_requested: false, eof_delivered: false, last_active: now, closed_at: None }
    }

    /// Append bytes as records; full symbols move to the outbound queue.
    fn write(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let room = SYM - self.pending.len();
            if room < 3 { self.seal_symbol(); continue; }
            let n = bytes.len().min(room - 2).min(MAX_REC);
            self.pending.extend_from_slice(&(n as u16).to_be_bytes());
            self.pending.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
    }

    fn seal_symbol(&mut self) {
        if self.pending.is_empty() { return; }
        let mut s = std::mem::replace(&mut self.pending, Vec::with_capacity(SYM));
        s.resize(SYM, 0); // a zero length field ends the records
        self.outq.push_back(s);
    }

    fn deliver(&mut self, ev: AppEv) {
        match &self.to_app {
            Some(t) => { let _ = t.send(ev); }
            None => self.inbox.push(ev),
        }
    }
}

struct Session {
    key: [u8; 32],
    counter: u64,
    replay: Replay,
    /// Path id -> (socket index, remote address).
    paths: Vec<Option<(usize, SocketAddr)>>,
    streams: HashMap<u16, Stream>,
    flows: HashMap<u16, GameFlow>,
    last_active: u64,
}

impl Session {
    fn known_paths(&self) -> Vec<(u8, usize, SocketAddr)> {
        self.paths.iter().enumerate().filter_map(|(i, p)| p.map(|(s, a)| (i as u8, s, a))).collect()
    }
}

pub struct Engine {
    socks: Vec<UdpSocket>,
    secret: Vec<u8>,
    is_server: bool,
    /// Client: its single session id. Server: unused.
    my_session: u64,
    sessions: HashMap<u64, Session>,
    cmds: mpsc::Receiver<Cmd>,
    on_target: Option<OnTarget>,
    out_dir: u8,
}

impl Engine {
    /// Client: `paths` are (socket, server address) pairs, one per network path.
    pub fn client(paths: Vec<(UdpSocket, SocketAddr)>, secret: &[u8], session: u64, cmds: mpsc::Receiver<Cmd>) -> std::io::Result<Engine> {
        let now = now_us();
        let mut socks = Vec::new();
        let mut known = Vec::new();
        for (i, (s, a)) in paths.into_iter().enumerate() { s.set_nonblocking(true)?; socks.push(s); known.push(Some((i, a))); }
        let mut sessions = HashMap::new();
        sessions.insert(session, Session { key: session_key(secret, session), counter: 0, replay: Replay::new(), paths: known, streams: HashMap::new(), flows: HashMap::new(), last_active: now });
        Ok(Engine { socks, secret: secret.to_vec(), is_server: false, my_session: session, sessions, cmds, on_target: None, out_dir: 0 })
    }

    pub fn server(sock: UdpSocket, secret: &[u8], cmds: mpsc::Receiver<Cmd>, on_target: OnTarget) -> std::io::Result<Engine> {
        sock.set_nonblocking(true)?;
        Ok(Engine { socks: vec![sock], secret: secret.to_vec(), is_server: true, my_session: 0, sessions: HashMap::new(), cmds, on_target: Some(on_target), out_dir: 1 })
    }

    fn ids(&self, base: u16) -> (u16, u16) {
        if self.is_server { (base + 1, base) } else { (base, base + 1) }
    }

    fn handle_cmd(&mut self, c: Cmd, now: u64) {
        match c {
            Cmd::Open { base, first, to_app, queued } => {
                let (o, i) = self.ids(base);
                let Some(sess) = self.sessions.get_mut(&self.my_session) else { return };
                let mut s = Stream::new(o, i, now, sess.paths.len(), queued);
                s.to_app = Some(to_app);
                s.write(&first);
                s.seal_symbol();
                sess.streams.insert(base, s);
            }
            Cmd::Attach { sess, base, ok, to_app, queued } => {
                let Some(s) = self.sessions.get_mut(&sess).and_then(|x| x.streams.get_mut(&base)) else { return };
                s.queued = queued;
                s.write(if ok { b"OK" } else { b"ERR" });
                s.seal_symbol();
                if ok {
                    s.to_app = to_app;
                    for ev in std::mem::take(&mut s.inbox) { s.deliver(ev); }
                } else {
                    s.eof_requested = true;
                }
            }
            Cmd::Data { sess, base, bytes } => {
                if let Some(s) = self.sessions.get_mut(&sess).and_then(|x| x.streams.get_mut(&base)) { s.write(&bytes); s.last_active = now; }
            }
            Cmd::Eof { sess, base } => {
                if let Some(s) = self.sessions.get_mut(&sess).and_then(|x| x.streams.get_mut(&base)) { s.eof_requested = true; }
            }
            Cmd::Associate { flow, sock } => {
                let _ = sock.set_nonblocking(true);
                if let Some(sess) = self.sessions.get_mut(&self.my_session) {
                    sess.flows.insert(flow, GameFlow { flow: game::Flow::new(now), sock, app_addr: None, resolved: HashMap::new() });
                }
            }
            Cmd::Dissociate { flow } => {
                if let Some(sess) = self.sessions.get_mut(&self.my_session) { sess.flows.remove(&flow); }
            }
        }
    }

    fn handle_packet(&mut self, sock_idx: usize, from: SocketAddr, raw: &[u8], now: u64) {
        if raw.len() < ENV_HDR + 16 + 6 { return; }
        let sid = u64::from_be_bytes(raw[0..8].try_into().unwrap());
        let dir = raw[8];
        if dir == self.out_dir { return; }
        let counter = u64::from_be_bytes(raw[9..17].try_into().unwrap());
        if !self.is_server && sid != self.my_session { return; }
        let key = match self.sessions.get(&sid) { Some(s) => s.key, None => session_key(&self.secret, sid) };
        let mut nonce = [0u8; 12];
        nonce[0] = dir;
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        let (hdr, rest) = raw.split_at(ENV_HDR);
        let (ct, tag) = rest.split_at(rest.len() - 16);
        let mut pkt = ct.to_vec();
        if !aead::open(&key, &nonce, hdr, &mut pkt, tag) { return; } // forged, corrupted or wrong key
        if pkt[0] == game::MAGIC { self.handle_game(sid, key, counter, sock_idx, from, &pkt, now); return; }
        let Ok((h, _)) = Header::parse(&pkt) else { return };
        let ids = self.ids(h.stream_id & !1);
        let is_server = self.is_server;
        let sess = self.sessions.entry(sid).or_insert_with(|| Session { key, counter: 0, replay: Replay::new(), paths: Vec::new(), streams: HashMap::new(), flows: HashMap::new(), last_active: now });
        if !sess.replay.check_and_set(counter) { return; }
        sess.last_active = now;
        // Learn where this path's packets come from (the server's view of the client's adapters).
        if is_server {
            let pid = h.path_id as usize;
            if pid < 16 {
                if sess.paths.len() <= pid { sess.paths.resize(pid + 1, None); }
                sess.paths[pid] = Some((sock_idx, from));
            }
        }
        let base = h.stream_id & !1;
        let (out_id, _) = ids;
        if !sess.streams.contains_key(&base) {
            let opens = is_server && h.stream_id == base && matches!(h.ptype, PacketType::Source | PacketType::Repair);
            if !opens || sess.streams.len() >= 4096 { return; }
            let (o, i) = ids;
            let n = sess.paths.len();
            sess.streams.insert(base, Stream::new(o, i, now, n, Arc::new(AtomicUsize::new(0))));
        }
        let s = sess.streams.get_mut(&base).unwrap();
        s.last_active = now;
        if h.stream_id == out_id {
            if h.ptype == PacketType::Feedback {
                if let Ok((_, body)) = Header::parse(&pkt) {
                    if let Ok(fb) = Feedback::parse(body) {
                        s.sched.ensure_paths(sess.paths.len());
                        s.sched.on_feedback(now, &fb.paths);
                        s.tx.set_rtt_hint(s.sched.max_rtt_us());
                    }
                }
            }
            s.tx.on_packet(now, &pkt);
        } else {
            s.rx.on_packet(now, &pkt);
        }
    }

    /// A game-mode frame arrived: deliver each datagram not seen before, right away.
    #[allow(clippy::too_many_arguments)]
    fn handle_game(&mut self, sid: u64, key: [u8; 32], counter: u64, sock_idx: usize, from: SocketAddr, pkt: &[u8], now: u64) {
        let Some((fid, pid)) = game::frame_ids(pkt) else { return };
        let is_server = self.is_server;
        let sess = self.sessions.entry(sid).or_insert_with(|| Session { key, counter: 0, replay: Replay::new(), paths: Vec::new(), streams: HashMap::new(), flows: HashMap::new(), last_active: now });
        if !sess.replay.check_and_set(counter) { return; }
        sess.last_active = now;
        if is_server && (pid as usize) < 16 {
            if sess.paths.len() <= pid as usize { sess.paths.resize(pid as usize + 1, None); }
            sess.paths[pid as usize] = Some((sock_idx, from));
        }
        if !sess.flows.contains_key(&fid) {
            if !is_server || sess.flows.len() >= 256 { return; }
            let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return };
            let _ = sock.set_nonblocking(true);
            sess.flows.insert(fid, GameFlow { flow: game::Flow::new(now), sock, app_addr: None, resolved: HashMap::new() });
        }
        let gf = sess.flows.get_mut(&fid).unwrap();
        gf.flow.last_active = now;
        for (addr, data) in gf.flow.receive(pkt) {
            if is_server {
                let to = match gf.resolved.get(&addr) { Some(a) => Some(*a), None => { let r = game::resolve(&addr); if let Some(a) = r { if gf.resolved.len() < 1024 { gf.resolved.insert(addr.clone(), a); } } r } };
                if let Some(to) = to { let _ = gf.sock.send_to(&data, to); }
            } else if let Some(app) = gf.app_addr {
                let mut out = Vec::with_capacity(3 + addr.len() + data.len());
                out.extend_from_slice(&[0, 0, 0]);
                out.extend_from_slice(&addr);
                out.extend_from_slice(&data);
                let _ = gf.sock.send_to(&out, app);
            }
        }
    }

    /// Encrypt and send one inner packet on one path.
    fn send_on(socks: &[UdpSocket], sid: u64, dir: u8, key: &[u8; 32], counter: &mut u64, sock: usize, to: SocketAddr, inner: &[u8], buf: &mut Vec<u8>) {
        buf.clear();
        buf.extend_from_slice(&sid.to_be_bytes());
        buf.push(dir);
        buf.extend_from_slice(&counter.to_be_bytes());
        let mut nonce = [0u8; 12];
        nonce[0] = dir;
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        *counter += 1;
        buf.extend_from_slice(inner);
        let (hdr, body) = buf.split_at_mut(ENV_HDR);
        let tag = aead::seal(key, &nonce, hdr, body);
        buf.extend_from_slice(&tag);
        let _ = socks[sock].send_to(buf, to);
    }

    /// Run forever.
    pub fn run(mut self) {
        let mut rbuf = vec![0u8; 65536];
        let mut out = Vec::with_capacity(2048);
        let mut env = Vec::with_capacity(2048);
        loop {
            let now = now_us();
            while let Ok(c) = self.cmds.try_recv() { self.handle_cmd(c, now); }
            let mut got = false;
            for i in 0..self.socks.len() {
                loop {
                    match self.socks[i].recv_from(&mut rbuf) {
                        Ok((n, from)) => { got = true; let b = rbuf[..n].to_vec(); self.handle_packet(i, from, &b, now_us()); }
                        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::ConnectionReset | ErrorKind::TimedOut | ErrorKind::Interrupted) => break,
                        Err(_) => break,
                    }
                }
            }
            let any_streams = self.sessions.values().any(|s| !s.streams.is_empty() || !s.flows.is_empty());
            let mut wake = now + if any_streams { 1_000 } else { 10_000 };
            let mut targets = Vec::new();
            let now = now_us();
            let dir = self.out_dir;
            let socks = &self.socks;
            for (&sid, sess) in self.sessions.iter_mut() {
                let paths = sess.known_paths();
                if paths.is_empty() { continue; }
                // Game mode: forward datagrams immediately, with backups, on every route.
                let mut dead_flows = Vec::new();
                for (&fid, gf) in sess.flows.iter_mut() {
                    loop {
                        let (n, src) = match gf.sock.recv_from(&mut rbuf) { Ok(x) => x, Err(_) => break };
                        got = true;
                        let frames = if self.is_server {
                            gf.flow.frame(fid, &game::addr_bytes(src), &rbuf[..n])
                        } else {
                            // SOCKS UDP request header: RSV(2) FRAG(1) ADDR... DATA
                            if n < 4 || rbuf[2] != 0 { continue; }
                            let Some(al) = game::addr_len(&rbuf[3..n]) else { continue };
                            gf.app_addr = Some(src);
                            gf.flow.frame(fid, &rbuf[3..3 + al], &rbuf[3 + al..n])
                        };
                        gf.flow.last_active = now;
                        for mut f in frames {
                            for &(pid, si, addr) in &paths { if f.len() > 4 { f[4] = pid; } Self::send_on(socks, sid, dir, &sess.key, &mut sess.counter, si, addr, &f, &mut env); }
                        }
                    }
                    // Timed frames: loss reports back to the sender, a final repair after a pause.
                    while let Some(mut f) = gf.flow.poll(fid, now) {
                        for &(pid, si, addr) in &paths { if f.len() > 4 { f[4] = pid; } Self::send_on(socks, sid, dir, &sess.key, &mut sess.counter, si, addr, &f, &mut env); }
                    }
                    if now.saturating_sub(gf.flow.last_active) > IDLE_TIMEOUT_US { dead_flows.push(fid); }
                }
                for f in dead_flows { sess.flows.remove(&f); }
                let mut dead = Vec::new();
                for (&base, s) in sess.streams.iter_mut() {
                    // Partial symbols go out right away: latency matters more than packing.
                    s.seal_symbol();
                    while s.tx.can_push() {
                        let Some(sym) = s.outq.pop_front() else { break };
                        s.queued.fetch_sub(sym.len().min(s.queued.load(Ordering::Relaxed)), Ordering::Relaxed);
                        s.tx.push(now, &sym);
                    }
                    if s.eof_requested && s.outq.is_empty() && s.pending.is_empty() { s.tx.finish(now); }
                    s.sched.ensure_paths(sess.paths.len());
                    for _ in 0..64 {
                        let Some(info) = s.tx.poll_transmit(now, &mut out) else { break };
                        if info.kind == TxKind::Ctrl || paths.len() == 1 {
                            for &(pid, si, addr) in &paths { stamp_path(&mut out, pid); Self::send_on(socks, sid, dir, &sess.key, &mut sess.counter, si, addr, &out, &mut env); if info.kind != TxKind::Ctrl { break; } }
                        } else {
                            let pid = s.sched.pick(now);
                            if s.sched.take_changed() { s.tx.on_path_change(now, s.sched.alive_rate_bps(out.len() + 61) as u64); s.tx.queue_repairs(s.sched.take_stranded()); }
                            let (pid, si, addr) = paths.iter().copied().find(|p| p.0 == pid).unwrap_or(paths[0]);
                            stamp_path(&mut out, pid);
                            Self::send_on(socks, sid, dir, &sess.key, &mut sess.counter, si, addr, &out, &mut env);
                        }
                    }
                    // Feedback is small: copy it onto every path so one dead path never blinds the peer.
                    while s.rx.poll_transmit(now, &mut out) {
                        for &(pid, si, addr) in &paths { stamp_path(&mut out, pid); Self::send_on(socks, sid, dir, &sess.key, &mut sess.counter, si, addr, &out, &mut env); }
                    }
                    while let Some((_, sym)) = s.rx.pop_delivered() {
                        let mut p = &sym[..];
                        while p.len() >= 2 {
                            let n = u16::from_be_bytes([p[0], p[1]]) as usize;
                            if n == 0 || n + 2 > p.len() { break; }
                            let rec = p[2..2 + n].to_vec();
                            p = &p[2 + n..];
                            if !s.got_first && self.is_server {
                                s.got_first = true;
                                targets.push((sid, base, String::from_utf8_lossy(&rec).to_string()));
                            } else {
                                s.deliver(AppEv::Data(rec));
                            }
                        }
                    }
                    if s.rx.is_finished() && !s.eof_delivered { s.eof_delivered = true; s.deliver(AppEv::Eof); }
                    if s.tx.is_done() && s.rx.is_finished() && s.closed_at.is_none() { s.closed_at = Some(now); }
                    if s.closed_at.is_some_and(|t| now - t > LINGER_US) || now.saturating_sub(s.last_active) > IDLE_TIMEOUT_US { dead.push(base); }
                    if let Some(w) = s.tx.next_wakeup() { wake = wake.min(w); }
                    if let Some(w) = s.rx.next_wakeup() { wake = wake.min(w); }
                }
                for k in dead {
                    if let Some(s) = sess.streams.remove(&k) { if !s.eof_delivered { if let Some(t) = s.to_app { let _ = t.send(AppEv::Eof); } } }
                }
            }
            if self.is_server { self.sessions.retain(|_, s| !s.streams.is_empty() || !s.flows.is_empty() || now.saturating_sub(s.last_active) < IDLE_TIMEOUT_US); }
            if let Some(cb) = self.on_target.as_mut() { for (sid, b, t) in targets { cb(sid, b, t); } }
            if !got {
                let wait = wake.saturating_sub(now_us()).min(10_000);
                if wait > 50 { std::thread::sleep(Duration::from_micros(wait)); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_window() {
        let mut r = Replay::new();
        assert!(r.check_and_set(5));
        assert!(!r.check_and_set(5));
        assert!(r.check_and_set(3));
        assert!(r.check_and_set(2000));
        assert!(!r.check_and_set(5)); // too old now
        assert!(r.check_and_set(1999));
        assert!(!r.check_and_set(1999));
        assert!(r.check_and_set(1000));
        assert!(!r.check_and_set(976)); // 2000 - 1024 = 976 is outside the window
    }
    #[test]
    fn session_keys_differ() {
        assert_ne!(session_key(b"k", 1), session_key(b"k", 2));
        assert_ne!(session_key(b"k", 1), session_key(b"j", 1));
    }
}
