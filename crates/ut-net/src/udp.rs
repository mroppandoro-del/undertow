//! Drive a Sender/Receiver over a real UDP socket.
//!
//! The state machines are sans-I/O; this module supplies the clock and the socket. It polls with
//! a short read timeout so pacing stays accurate, and ignores the errors Windows reports for
//! ordinary UDP situations (ICMP port unreachable shows up as ConnectionReset on the next recv).
use crate::{Receiver, Sender};
use ut_core::clock::now_us;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

fn benign(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused | ErrorKind::Interrupted)
}

/// Sleep until `until` (at most 1 ms), so the loop neither spins nor oversleeps pacing.
fn idle(until: Option<u64>) {
    let now = now_us();
    let wait = until.map(|t| t.saturating_sub(now)).unwrap_or(1_000).min(1_000);
    if wait > 50 { std::thread::sleep(Duration::from_micros(wait)); }
}

/// Drive a Sender over a UDP socket until done (or until `stop` returns true).
/// `next_symbol` fills the buffer with the next symbol and returns false at end of data.
pub fn run_sender(sock: &UdpSocket, peer: SocketAddr, sender: &mut Sender,
                  next_symbol: &mut dyn FnMut(&mut Vec<u8>) -> bool,
                  stop: &mut dyn FnMut(&Sender) -> bool) -> io::Result<()> {
    let mut out = Vec::with_capacity(2048);
    let mut sym = Vec::with_capacity(2048);
    let mut rbuf = vec![0u8; 65536];
    let mut eof = false;
    sock.set_nonblocking(true)?;
    loop {
        let now = now_us();
        while !eof && sender.can_push() {
            sym.clear();
            if next_symbol(&mut sym) { sender.push(now, &sym); } else { eof = true; sender.finish(now); }
        }
        for _ in 0..64 {
            match sender.poll_transmit(now_us(), &mut out) {
                Some(_) => match sock.send_to(&out, peer) {
                    Ok(_) => {}
                    Err(e) if benign(&e) => {}
                    Err(e) => return Err(e),
                },
                None => break,
            }
        }
        if sender.is_done() || stop(sender) { return Ok(()); }
        let mut got = false;
        loop {
            match sock.recv_from(&mut rbuf) {
                Ok((n, from)) => { got = true; if from == peer { sender.on_packet(now_us(), &rbuf[..n]); } }
                Err(e) if benign(&e) => break,
                Err(e) => return Err(e),
            }
        }
        if !got { idle(sender.next_wakeup()); }
    }
}

/// One path of a multipath sender: a socket (bind it to the local address of the interface to
/// use, e.g. the Wi-Fi or the phone-tether adapter) and where to send.
pub struct UdpPath { pub sock: UdpSocket, pub dest: SocketAddr }

/// Like [`run_sender`], but spreads packets over several paths with a
/// [`PathScheduler`](crate::multipath::PathScheduler). Fountain mode is the one that benefits:
/// any packet from any path is useful, and a path that dies only removes capacity.
pub fn run_sender_multi(paths: &[UdpPath], sender: &mut Sender,
                        next_symbol: &mut dyn FnMut(&mut Vec<u8>) -> bool,
                        stop: &mut dyn FnMut(&Sender) -> bool) -> io::Result<()> {
    use crate::multipath::{stamp_path, PathScheduler};
    use ut_core::wire::{Feedback, Header, PacketType};
    let mut sched = PathScheduler::new(paths.len(), now_us());
    let mut out = Vec::with_capacity(2048);
    let mut sym = Vec::with_capacity(2048);
    let mut rbuf = vec![0u8; 65536];
    let mut eof = false;
    for p in paths { p.sock.set_nonblocking(true)?; }
    loop {
        let now = now_us();
        while !eof && sender.can_push() {
            sym.clear();
            if next_symbol(&mut sym) { sender.push(now, &sym); } else { eof = true; sender.finish(now); }
        }
        for _ in 0..64 {
            let Some(info) = sender.poll_transmit(now_us(), &mut out) else { break };
            if info.kind == crate::TxKind::Ctrl {
                for (i, p) in paths.iter().enumerate() { stamp_path(&mut out, i as u8); let _ = p.sock.send_to(&out, p.dest); }
                continue;
            }
            let i = sched.pick(now_us()) as usize;
            if sched.take_changed() { sender.on_path_change(now_us(), sched.alive_rate_bps(out.len() + 28) as u64); sender.queue_repairs(sched.take_stranded()); }
            stamp_path(&mut out, i as u8);
            match paths[i].sock.send_to(&out, paths[i].dest) { Ok(_) => {}, Err(e) if benign(&e) => {}, Err(_) => {} }
        }
        if sender.is_done() || stop(sender) { return Ok(()); }
        let mut got = false;
        for p in paths {
            loop {
                match p.sock.recv_from(&mut rbuf) {
                    Ok((n, from)) => {
                        got = true;
                        if from != p.dest { continue; }
                        let pkt = &rbuf[..n];
                        if let Ok((h, body)) = Header::parse(pkt) {
                            if h.ptype == PacketType::Feedback {
                                if let Ok(fb) = Feedback::parse(body) { sched.on_feedback(now_us(), &fb.paths); sender.set_rtt_hint(sched.max_rtt_us()); }
                            }
                        }
                        sender.on_packet(now_us(), pkt);
                    }
                    Err(e) if benign(&e) => break,
                    Err(_) => break,
                }
            }
        }
        if !got { idle(sender.next_wakeup()); }
    }
}

/// Drive a Receiver until finished (or `stop`). Returns the peer address.
/// After finishing it lingers briefly to answer the sender's Fin so the sender can close too.
pub fn run_receiver(sock: &UdpSocket, receiver: &mut Receiver,
                    deliver: &mut dyn FnMut(u32, &[u8]),
                    stop: &mut dyn FnMut(&Receiver) -> bool) -> io::Result<SocketAddr> {
    let mut out = Vec::with_capacity(2048);
    let mut rbuf = vec![0u8; 65536];
    let mut peer: Option<SocketAddr> = None;
    // Multipath: where each path's packets come from (path id = header byte 4).
    let mut path_addrs: std::collections::BTreeMap<u8, SocketAddr> = std::collections::BTreeMap::new();
    let mut finished_at: Option<u64> = None;
    sock.set_nonblocking(true)?;
    loop {
        let mut got = false;
        loop {
            match sock.recv_from(&mut rbuf) {
                Ok((n, from)) => {
                    got = true;
                    if peer.is_none() { peer = Some(from); }
                    let pid = if n > 4 { rbuf[4] } else { 0 };
                    let known = path_addrs.entry(pid).or_insert(from);
                    if *known == from { receiver.on_packet(now_us(), &rbuf[..n]); }
                }
                Err(e) if benign(&e) => break,
                Err(e) => return Err(e),
            }
        }
        while let Some((i, d)) = receiver.pop_delivered() { deliver(i, &d); }
        if peer.is_some() {
            // Feedback is small: send it back along every path so one dead path never blinds
            // the sender.
            while receiver.poll_transmit(now_us(), &mut out) {
                for (&pid, &addr) in &path_addrs {
                    if out.len() > 4 { out[4] = pid; }
                    match sock.send_to(&out, addr) { Ok(_) => {}, Err(e) if benign(&e) => {}, Err(e) => return Err(e) }
                }
            }
        }
        if receiver.is_finished() && finished_at.is_none() { finished_at = Some(now_us()); }
        if let (Some(t), Some(p)) = (finished_at, peer) {
            if now_us() - t > 300_000 { return Ok(p); }
        }
        if !got { idle(receiver.next_wakeup()); }
        if stop(receiver) {
            return peer.ok_or_else(|| io::Error::new(ErrorKind::Other, "stopped before any data"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{payload, Config, Mode};
    use ut_impair::{LinkConfig, Relay};

    fn transfer(mode: Mode, loss: f64) {
        let n_syms = 1500u32; // 1.8 MB
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();
        let cfg = Config { mode, initial_rate_bps: 20_000_000, ..Default::default() };
        let (target, relay) = if loss > 0.0 {
            let l = LinkConfig { loss, delay_us: 10_000, seed: 3, ..Default::default() };
            let r = Relay::spawn("127.0.0.1:0".parse().unwrap(), rx_addr, l, LinkConfig { delay_us: 10_000, seed: 4, ..Default::default() }).unwrap();
            (r.local_addr(), Some(r))
        } else { (rx_addr, None) };
        let rcfg = cfg.clone();
        let h = std::thread::spawn(move || {
            let mut r = Receiver::new(rcfg, now_us());
            let mut ok = 0u32;
            let deadline = now_us() + 50_000_000;
            run_receiver(&rx_sock, &mut r, &mut |i, d| { if payload::check_bulk(i, d) { ok += 1 } }, &mut |_| now_us() > deadline).unwrap();
            ok
        });
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut s = Sender::new(cfg, now_us());
        let mut i = 0u32;
        let deadline = now_us() + 50_000_000;
        run_sender(&tx, target, &mut s, &mut |b| { if i >= n_syms { return false; } b.resize(1200, 0); payload::fill_bulk(i, b); i += 1; true }, &mut |_| now_us() > deadline).unwrap();
        assert!(s.is_done(), "sender not done: {:?}", s.stats());
        assert_eq!(h.join().unwrap(), n_syms);
        if let Some(r) = relay { r.stop(); }
    }

    #[test] fn udp_fountain_clean() { transfer(Mode::Fountain, 0.0) }

    /// Two relays (two "routes") into one receiver; the better route is cut mid-transfer.
    #[test]
    fn udp_multipath_survives_cut() {
        let n_syms = 4000u32; // 4.8 MB
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();
        let cfg = Config { mode: Mode::Fountain, initial_rate_bps: 20_000_000, ..Default::default() };
        let mk = |loss: f64, d: u64, rate: u64, seed: u64| Relay::spawn("127.0.0.1:0".parse().unwrap(), rx_addr,
            LinkConfig { loss, delay_us: d, rate_bps: rate, seed, ..Default::default() }, LinkConfig { delay_us: d, seed: seed + 1, ..Default::default() }).unwrap();
        let a = mk(0.03, 10_000, 40_000_000, 1);
        let b = mk(0.01, 25_000, 20_000_000, 3);
        let rcfg = cfg.clone();
        let h = std::thread::spawn(move || {
            let mut r = Receiver::new(rcfg, now_us());
            let mut ok = 0u32;
            let deadline = now_us() + 50_000_000;
            run_receiver(&rx_sock, &mut r, &mut |i, d| { if payload::check_bulk(i, d) { ok += 1 } }, &mut |_| now_us() > deadline).unwrap();
            ok
        });
        let paths = vec![
            UdpPath { sock: UdpSocket::bind("127.0.0.1:0").unwrap(), dest: a.local_addr() },
            UdpPath { sock: UdpSocket::bind("127.0.0.1:0").unwrap(), dest: b.local_addr() },
        ];
        let mut s = Sender::new(cfg, now_us());
        let mut i = 0u32;
        let t0 = now_us();
        let mut cut = false;
        let a_cfg = LinkConfig { loss: 1.0, delay_us: 10_000, seed: 1, ..Default::default() };
        run_sender_multi(&paths, &mut s, &mut |b| { if i >= n_syms { return false; } b.resize(1200, 0); payload::fill_bulk(i, b); i += 1; true },
            &mut |_| { if !cut && now_us() - t0 > 300_000 { cut = true; a.set_config(a_cfg.clone(), a_cfg.clone()); } now_us() - t0 > 50_000_000 }).unwrap();
        assert!(s.is_done(), "multipath sender not done: {:?}", s.stats());
        assert_eq!(h.join().unwrap(), n_syms);
        a.stop(); b.stop();
    }
    #[test] fn udp_fountain_lossy() { transfer(Mode::Fountain, 0.05) }
    #[test] fn udp_arq_lossy() { transfer(Mode::Arq, 0.05) }
}
