//! UDP relay applying a LinkModel in each direction.
//!
//! Threads:
//! - one receive thread on the listening (client-facing) socket: packets go through the forward
//!   [`LinkModel`] and, if delivered, are scheduled towards `upstream`;
//! - one receive thread on the upstream-facing socket (connected to `upstream`): packets go
//!   through the reverse model and are scheduled back to the most recent client address;
//! - one scheduler thread holding a binary heap of `(deliver_at_us, seq, dst, bytes)`. It sleeps
//!   until the next deadline in slices of at most 1 ms (so newly scheduled earlier packets are
//!   noticed) and spins only for the final ~200 us.
//!
//! All threads poll a shutdown flag; receive sockets use short read timeouts so
//! [`Relay::stop`] joins everything promptly. Packets still waiting in the heap at shutdown are
//! discarded.
use crate::{LinkConfig, LinkModel, LinkStats};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Read timeout of the receive sockets (bounds how long `stop` waits for receive threads).
const RECV_POLL: Duration = Duration::from_millis(20);
/// How long the scheduler waits on its condvar when nothing is pending.
const IDLE_WAIT: Duration = Duration::from_millis(20);
/// Longest single sleep while a packet is pending.
const MAX_SLEEP_SLICE_US: u64 = 1_000;
/// Busy-wait only for the last this-many microseconds before a deadline.
const SPIN_US: u64 = 200;
/// Packets waiting in the scheduler beyond this are discarded (memory bound, ~100 MB worst case).
const MAX_PENDING: usize = 65_536;
/// Receive buffer: larger than any UDP datagram.
const RECV_BUF: usize = 65_536;
/// Requested OS socket buffer size (best effort).
const SOCK_BUF_BYTES: i32 = 4 * 1024 * 1024;

/// A running UDP impairment relay. Dropping it also stops it.
pub struct Relay {
    local: SocketAddr,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Relay {
    /// Listen on `listen`. Packets from a client go (impaired by `fwd`) to `upstream`; packets from
    /// upstream go back (impaired by `rev`) to the most recent client address.
    pub fn spawn(
        listen: SocketAddr,
        upstream: SocketAddr,
        fwd: LinkConfig,
        rev: LinkConfig,
    ) -> std::io::Result<Relay> {
        let client_sock = UdpSocket::bind(listen)?;
        let local = client_sock.local_addr()?;
        let up_sock = UdpSocket::bind(upstream_bind_addr(upstream))?;
        up_sock.connect(upstream)?;
        for s in [&client_sock, &up_sock] {
            sockbuf::enlarge(s, SOCK_BUF_BYTES);
            s.set_read_timeout(Some(RECV_POLL))?;
        }

        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                fwd: LinkModel::new(fwd),
                rev: LinkModel::new(rev),
                heap: BinaryHeap::new(),
                next_seq: 0,
                client: None,
                overflow_drops: 0,
            }),
            wake: Condvar::new(),
            shutdown: AtomicBool::new(false),
            epoch: Instant::now(),
        });

        let mut relay = Relay { local, shared: shared.clone(), threads: Vec::with_capacity(3) };
        let spawned = (|| -> io::Result<()> {
            let (sh, sock) = (shared.clone(), client_sock.try_clone()?);
            relay.threads.push(spawn_named("fl-relay-client-rx", move || sh.client_rx_loop(&sock))?);
            let (sh, sock) = (shared.clone(), up_sock.try_clone()?);
            relay.threads.push(spawn_named("fl-relay-upstream-rx", move || sh.upstream_rx_loop(&sock))?);
            let sh = shared.clone();
            relay
                .threads
                .push(spawn_named("fl-relay-scheduler", move || sh.scheduler_loop(&client_sock, &up_sock))?);
            Ok(())
        })();
        // On failure, dropping `relay` joins whatever was started.
        spawned.map(|_| relay)
    }

    /// The address the relay listens on for clients (useful when `listen` had port 0).
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Replace both link configurations live (queue state and RNG continue).
    pub fn set_config(&self, fwd: LinkConfig, rev: LinkConfig) {
        let mut st = self.shared.lock();
        st.fwd.set_config(fwd);
        st.rev.set_config(rev);
    }

    /// Microwave on the forward direction: extra loss for duration_us starting now.
    pub fn outage(&self, duration_us: u64, loss: f64) {
        let now = self.shared.now_us();
        let mut st = self.shared.lock();
        st.fwd.outage(now, now.saturating_add(duration_us), loss);
    }

    /// Link counters `(fwd, rev)`.
    pub fn stats(&self) -> (LinkStats, LinkStats) {
        let st = self.shared.lock();
        (st.fwd.stats(), st.rev.stats())
    }

    /// Packets the model delivered but the relay discarded because more than 65 536 packets were
    /// already waiting in the scheduler (a memory bound; normally 0).
    pub fn overflow_drops(&self) -> u64 {
        self.shared.lock().overflow_drops
    }

    /// Stop all threads and wait for them; pending packets are discarded.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.shared.shutdown.store(true, AtomicOrdering::SeqCst);
        self.shared.wake.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Where a scheduled packet goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dst {
    /// To the upstream server (forward direction).
    Upstream,
    /// To the most recent client address at send time (reverse direction).
    Client,
}

/// A packet waiting for its delivery time. Ordered so that `BinaryHeap` pops the earliest
/// `(at_us, seq)` first.
struct Pending {
    at_us: u64,
    seq: u64,
    dst: Dst,
    bytes: Vec<u8>,
}

impl PartialEq for Pending {
    fn eq(&self, other: &Self) -> bool {
        self.at_us == other.at_us && self.seq == other.seq
    }
}
impl Eq for Pending {}
impl PartialOrd for Pending {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Pending {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: smallest (at_us, seq) is the heap's maximum.
        (other.at_us, other.seq).cmp(&(self.at_us, self.seq))
    }
}

/// Mutable relay state, behind one mutex.
struct State {
    fwd: LinkModel,
    rev: LinkModel,
    heap: BinaryHeap<Pending>,
    next_seq: u64,
    client: Option<SocketAddr>,
    overflow_drops: u64,
}

/// State shared by the handle and the threads.
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    shutdown: AtomicBool,
    epoch: Instant,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic in another thread must not take the relay down with poisoning.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn now_us(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn stopping(&self) -> bool {
        self.shutdown.load(AtomicOrdering::SeqCst)
    }

    /// Offer one received datagram to the model of its direction and schedule it if delivered.
    fn ingress(&self, dst: Dst, from: Option<SocketAddr>, data: &[u8]) {
        let now = self.now_us();
        let mut st = self.lock();
        let fate = match dst {
            Dst::Upstream => {
                st.client = from;
                st.fwd.offer(now, data.len())
            }
            Dst::Client => {
                if st.client.is_none() {
                    return; // nobody to answer yet
                }
                st.rev.offer(now, data.len())
            }
        };
        let at_us = match fate {
            crate::Fate::Deliver { at_us } => at_us,
            crate::Fate::Drop(_) => return,
        };
        if st.heap.len() >= MAX_PENDING {
            st.overflow_drops += 1;
            return;
        }
        let seq = st.next_seq;
        st.next_seq += 1;
        let new_earliest = st.heap.peek().map_or(true, |p| at_us < p.at_us);
        st.heap.push(Pending { at_us, seq, dst, bytes: data.to_vec() });
        drop(st);
        if new_earliest {
            self.wake.notify_one();
        }
    }

    /// Receive loop of the client-facing socket.
    fn client_rx_loop(&self, sock: &UdpSocket) {
        let mut buf = vec![0u8; RECV_BUF];
        while !self.stopping() {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => self.ingress(Dst::Upstream, Some(from), &buf[..n]),
                Err(e) => recv_error_pause(&e),
            }
        }
    }

    /// Receive loop of the upstream-facing (connected) socket.
    fn upstream_rx_loop(&self, sock: &UdpSocket) {
        let mut buf = vec![0u8; RECV_BUF];
        while !self.stopping() {
            match sock.recv(&mut buf) {
                Ok(n) => self.ingress(Dst::Client, None, &buf[..n]),
                Err(e) => recv_error_pause(&e),
            }
        }
    }

    /// Scheduler: sends each pending packet at its delivery time.
    fn scheduler_loop(&self, client_sock: &UdpSocket, up_sock: &UdpSocket) {
        let mut due: Vec<(Pending, Option<SocketAddr>)> = Vec::new();
        while !self.stopping() {
            let next_at = {
                let mut st = self.lock();
                let now = self.now_us();
                while st.heap.peek().is_some_and(|p| p.at_us <= now) {
                    if let Some(p) = st.heap.pop() {
                        due.push((p, st.client));
                    }
                }
                let next_at = st.heap.peek().map(|p| p.at_us);
                if due.is_empty() && next_at.is_none() {
                    // Idle: wait for ingress to notify (or the timeout, to re-check shutdown).
                    let _ = self.wake.wait_timeout(st, IDLE_WAIT);
                    continue;
                }
                next_at
            };

            if !due.is_empty() {
                for (p, client) in due.drain(..) {
                    send_one(client_sock, up_sock, &p, client);
                }
                continue; // re-check: more may have become due while sending
            }
            if let Some(at) = next_at {
                self.wait_until(at);
            }
        }
    }

    /// Sleep towards `at_us` in slices of at most 1 ms, then spin for the final ~200 us.
    fn wait_until(&self, at_us: u64) {
        let remaining = at_us.saturating_sub(self.now_us());
        if remaining > SPIN_US {
            let slice = (remaining - SPIN_US).min(MAX_SLEEP_SLICE_US);
            thread::sleep(Duration::from_micros(slice));
        } else {
            while self.now_us() < at_us && !self.stopping() {
                std::hint::spin_loop();
            }
        }
    }
}

/// Send one scheduled packet; send errors (unreachable peer, full buffer) are ignored like loss.
fn send_one(client_sock: &UdpSocket, up_sock: &UdpSocket, p: &Pending, client: Option<SocketAddr>) {
    let _ = match p.dst {
        Dst::Upstream => up_sock.send(&p.bytes),
        Dst::Client => match client {
            Some(addr) => client_sock.send_to(&p.bytes, addr),
            None => return,
        },
    };
}

/// Handle a receive error: timeouts and Windows' WSAECONNRESET (an ICMP port-unreachable from an
/// earlier send) are benign; anything else pauses briefly so the loop cannot spin hot.
fn recv_error_pause(e: &io::Error) {
    let benign = matches!(
        e.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    ) || e.raw_os_error() == Some(10054);
    if !benign {
        thread::sleep(Duration::from_millis(1));
    }
}

/// Local address for the upstream-facing socket: loopback if upstream is loopback, else the
/// unspecified address of the same family, with an ephemeral port.
fn upstream_bind_addr(upstream: SocketAddr) -> SocketAddr {
    let ip: IpAddr = match upstream.ip() {
        IpAddr::V4(v4) if v4.is_loopback() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(v6) if v6.is_loopback() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    SocketAddr::new(ip, 0)
}

fn spawn_named<F: FnOnce() + Send + 'static>(name: &str, f: F) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.to_string()).spawn(f)
}

/// Best-effort enlargement of SO_RCVBUF / SO_SNDBUF so bursts at tens of Mbit/s are not dropped
/// by the OS before the receive thread runs.
#[cfg(windows)]
mod sockbuf {
    use std::net::UdpSocket;
    use std::os::windows::io::AsRawSocket;

    const SOL_SOCKET: i32 = 0xffff;
    const SO_SNDBUF: i32 = 0x1001;
    const SO_RCVBUF: i32 = 0x1002;

    #[link(name = "ws2_32")]
    extern "system" {
        /// Winsock `setsockopt` (SOCKET is UINT_PTR on Windows).
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
    }

    /// Request `bytes` for both socket buffers; failures are ignored (the OS default still works).
    pub fn enlarge(sock: &UdpSocket, bytes: i32) {
        let raw = sock.as_raw_socket() as usize;
        for opt in [SO_RCVBUF, SO_SNDBUF] {
            // SAFETY: `raw` is the live socket handle owned by `sock`, which outlives this call;
            // `optval` points to a valid i32 and `optlen` is its exact size. setsockopt does not
            // retain the pointer.
            unsafe {
                setsockopt(raw, SOL_SOCKET, opt, (&bytes as *const i32).cast::<u8>(), 4);
            }
        }
    }
}

#[cfg(not(windows))]
mod sockbuf {
    /// No-op off Windows (the defaults are adequate for tests).
    pub fn enlarge(_sock: &std::net::UdpSocket, _bytes: i32) {}
}
