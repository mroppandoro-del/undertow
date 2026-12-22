# Undertow: build contract

Undertow is a user-space tool that sends data as **equations instead of numbered packets**.
The sender transmits source symbols plus random linear combinations (over GF(2^8)) of a sliding
window of recent symbols. The receiver never asks for "packet #17"; it reports how many degrees of
freedom (DoF) it still lacks, and any fresh combination fills the gap. Its rate controller does not
treat random loss as congestion, but still backs off when queues grow.

It runs as an ordinary program: **no admin rights, no drivers, no system settings changed, no
downloaded libraries.** Everything is Rust `std` only (edition 2021, no crates.io dependencies).

This file is the contract between parallel builders. **The public items listed here are frozen.**
You may add private items, and add public items inside the files you own, but do not change or
remove a listed signature. If a listed signature is impossible to implement, implement the closest
thing, keep the listed one compiling, and say so in your final report.

## Repository layout and ownership

```
undertow/
  Cargo.toml                 workspace (members: crates/*)
  SPEC.md                    this file (read-only for builders)
  crates/ut-core/            lib: gf256, rng, coding (Encoder/Decoder), wire, clock      [owner: core]
  crates/ut-impair/          lib: LinkModel (loss/delay/jitter/bottleneck), UDP relay     [owner: impair]
  crates/ut-net/             lib: Sender/Receiver state machines, CC, sim, UDP driver     [owner: net]
  crates/undertow/           bin `undertow`: CLI, dashboard server, bench, probe, ...     [owner: cli]
  crates/undertow/assets/dash.html   the live dashboard page                              [owner: dash]
  crates/ut-tunnel/           lib: SOCKS5 tunnel over fountain streams + auth (SHA-256/HMAC) [owner: tunnel]
```

Each builder edits only the files it owns. Stubs for every file already exist and compile.
When building, use your own target directory to avoid lock contention:
`CARGO_TARGET_DIR=target/<owner> cargo test -p <crate>` (for example `target/core`).
The machine is Windows 11 with the `x86_64-pc-windows-gnu` toolchain; run cargo from Git Bash
or PowerShell. Use `--offline` (there are no dependencies to fetch).

General rules for all code:
- No `unsafe` except the tiny, documented Winsock `setsockopt` FFI allowed in ut-net/ut-impair to
  enlarge UDP buffers (optional).
- No panics on malformed network input: parse errors are returned or the packet is dropped.
- All multi-byte wire fields are **big-endian**.
- Time is `u64` microseconds. In sans-I/O code, time is always passed in (`now_us`); never read
  the clock inside state machines (so the simulator can run in virtual time).
- Keep code readable: modules, doc comments on public items, no giant functions.

---

## ut-core

### `clock`
```rust
/// Monotonic microseconds since the first call in this process.
pub fn now_us() -> u64;
```

### `gf256` — GF(2^8), polynomial 0x11D, generator 2
```rust
pub fn mul(a: u8, b: u8) -> u8;
pub fn inv(a: u8) -> u8;              // panics only on a == 0 (programmer error)
pub fn div(a: u8, b: u8) -> u8;       // b != 0
/// dst[i] ^= c * src[i] for all i (dst.len() == src.len()). c == 0 is a no-op, c == 1 is XOR.
pub fn mul_add_row(dst: &mut [u8], src: &[u8], c: u8);
/// row[i] = c * row[i]
pub fn scale_row(row: &mut [u8], c: u8);
```
Use log/exp tables plus a 256x256 multiplication table (built once, e.g. `OnceLock` or `const fn`)
so `mul_add_row` is a table lookup per byte. Target: >= 500 MB/s for `mul_add_row` in release.

### `rng` — the coefficient generator (must be bit-exact; a Python reference will be checked against it)
```rust
pub fn splitmix64(state: &mut u64) -> u64;
pub struct Xoshiro128ss { s: [u32; 4] }
impl Xoshiro128ss {
    pub fn from_seed_u64(seed: u64) -> Self;
    pub fn next_u32(&mut self) -> u32;
}
/// Coefficients for a repair over symbols [start, start+len): out[k] multiplies symbol start+k.
/// out is cleared and filled with len values, each in 1..=255.
pub fn repair_coeffs(seed: u32, start: u32, len: u16, out: &mut Vec<u8>);
```
Exact algorithm (all arithmetic wrapping):
```
splitmix64(state): state += 0x9E3779B97F4A7C15; z = state;
                   z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9;
                   z = (z ^ (z >> 27)) * 0x94D049BB133111EB;
                   return z ^ (z >> 31)
from_seed_u64(seed): x = seed; a = splitmix64(&x); b = splitmix64(&x);
                   s = [a as u32, (a >> 32) as u32, b as u32, (b >> 32) as u32];
                   if s == [0,0,0,0] { s[0] = 1 }
next_u32():        result = rotl(s[1] * 5, 7) * 9; t = s[1] << 9;
                   s[2] ^= s[0]; s[3] ^= s[1]; s[1] ^= s[2]; s[0] ^= s[3];
                   s[2] ^= t; s[3] = rotl(s[3], 11); return result
repair_coeffs(seed, start, len): rng = from_seed_u64(((seed as u64) << 32) | start as u64);
                   for k in 0..len: out.push(1 + (rng.next_u32() % 255) as u8)
```

### `coding` — sliding-window systematic RLNC
Symbols are indexed by `u32` from 0. Every symbol is exactly `symbol_size` bytes (shorter input is
zero-padded; framing of real lengths is the application's job).
A repair over `(start, len, seed)` has payload `sum_{k<len} c_k * S_{start+k}` with
`c = repair_coeffs(seed, start, len)`.

```rust
pub struct Encoder { /* private */ }
impl Encoder {
    pub fn new(symbol_size: usize) -> Self;
    pub fn symbol_size(&self) -> usize;
    /// Append one source symbol (data.len() <= symbol_size; zero-padded). Returns its index.
    pub fn push(&mut self, data: &[u8]) -> u32;
    /// Source symbol idx if still held.
    pub fn source(&self, idx: u32) -> Option<&[u8]>;
    /// Write the repair payload for (start, len, seed) into out (resized to symbol_size).
    /// Returns false (and leaves out unspecified) if [start, start+len) is not fully held.
    pub fn repair(&self, start: u32, len: u16, seed: u32, out: &mut Vec<u8>) -> bool;
    /// Forget symbols < idx (the receiver has them). Never moves base backwards.
    pub fn release_upto(&mut self, idx: u32);
    /// Held window is [base, end).
    pub fn base(&self) -> u32;
    pub fn end(&self) -> u32;
}

pub struct Decoder { /* private */ }
impl Decoder {
    /// max_window: largest span of undecoded symbols accepted; equations reaching beyond
    /// decoded_upto + max_window are rejected (return false).
    pub fn new(symbol_size: usize, max_window: u32) -> Self;
    /// Returns true if the packet was innovative (increased knowledge).
    pub fn add_source(&mut self, idx: u32, data: &[u8]) -> bool;
    pub fn add_repair(&mut self, start: u32, len: u16, seed: u32, data: &[u8]) -> bool;
    /// Next symbol in order, once it is solved. Advances decoded_upto.
    pub fn pop_decoded(&mut self) -> Option<(u32, Vec<u8>)>;
    /// Every symbol < decoded_upto has been popped.
    pub fn decoded_upto(&self) -> u32;
    /// Every symbol < solved_upto is solved (popped or ready to pop).
    pub fn solved_upto(&self) -> u32;
    /// One past the highest symbol index referenced by any packet so far.
    pub fn known_end(&self) -> u32;
    /// Unsolved symbols in [decoded_upto, known_end) minus pending (partially solved) equations.
    pub fn dof_missing(&self) -> u32;
    /// Number of pending equations not yet fully solved.
    pub fn pending_rows(&self) -> usize;
}
```
Decoder algorithm: online Gaussian elimination in reduced row-echelon form over the window of
unsolved symbols. On a repair: subtract out symbols already solved (payload ^= c*S), drop
positions below `decoded_upto`, reduce the remaining row against existing pivot rows, normalize, and
back-substitute so every stored row stays reduced. A row with a single nonzero coefficient solves its
symbol. Source packets take a fast path (no matrix work when there is no pending row touching
them; otherwise they reduce existing rows). Memory for popped symbols is released.

### `wire` — packet format
```rust
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PacketType { #[default] Source = 0, Repair = 1, Feedback = 2, Probe = 3, Ctrl = 4 }

pub mod flags {
    pub const LAST: u8 = 1;      // last source symbol of the stream
    pub const DEADLINE: u8 = 2;  // repair sent because a deadline is near
    pub const RETX: u8 = 4;      // ARQ retransmission of a source symbol
    pub const TAIL: u8 = 8;      // tail-probe repair
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Header {
    pub ptype: PacketType,
    pub stream_id: u16,
    pub path_id: u8,
    pub flags: u8,
    pub pkt_seq: u32,   // per-path send sequence, for loss/RTT accounting only
    pub sym_idx: u32,   // Source: symbol index. Repair: window start.
    pub win_len: u16,   // Repair: number of symbols combined. Else 0.
    pub seed: u32,      // Repair: coefficient seed. Else 0.
    pub tx_us: u32,     // sender clock, microseconds, truncated to u32 (wraps; use wrapping_sub)
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError { TooShort, BadVersion, BadType, BadBody }

impl Header {
    pub fn write(&self, out: &mut Vec<u8>);                       // appends HEADER_LEN bytes
    pub fn parse(buf: &[u8]) -> Result<(Header, &[u8]), WireError>; // returns header and body
}
```
Header layout: `[0]ver [1]type [2..4]stream_id [4]path_id [5]flags [6..10]pkt_seq [10..14]sym_idx
[14..16]win_len [16..20]seed [20..24]tx_us`.
Source and Repair bodies are exactly `symbol_size` bytes.

```rust
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Feedback {
    pub decoded_upto: u32,  // receiver holds every symbol < this (fountain: solved; ARQ: cumulative)
    pub dof_missing: u16,   // fountain: DoF still lacking in the window; ARQ: 0
    pub known_end: u32,     // one past highest symbol index referenced so far
    pub highest_seq: u32,   // highest pkt_seq received on this path
    pub recv_count: u32,    // total data packets received on this path (cumulative, wraps)
    pub lost_count: u32,    // total data packets inferred lost from pkt_seq gaps (cumulative, wraps)
    pub echo_tx_us: u32,    // tx_us of the packet with highest_seq
    pub hold_us: u32,       // time between receiving that packet and sending this feedback
    pub delivery_bps: u64,  // receiver-measured arrival rate of data packets (bits/s, recent)
    pub fb_seq: u32,        // feedback sequence number
    pub sack: Vec<(u32, u32)>, // ARQ only: up to 32 half-open ranges [a, b) of received symbols >= decoded_upto
}
impl Feedback {
    pub fn write(&self, out: &mut Vec<u8>);
    pub fn parse(body: &[u8]) -> Result<Feedback, WireError>;
}
```
Feedback body layout: `decoded_upto u32 | dof_missing u16 | known_end u32 | highest_seq u32 |
recv_count u32 | lost_count u32 | echo_tx_us u32 | hold_us u32 | delivery_bps u64 | fb_seq u32 |
n_sack u8 | n_sack x (a u32, b u32)`. Parsing rejects n_sack > 32 or truncated bodies.

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlKind { Hello = 0, Fin = 1, FinAck = 2, Keepalive = 3 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ctrl { pub kind: CtrlKind, pub symbol_size: u16, pub total_symbols: u32, pub mode: u8 }
impl Ctrl {
    pub fn write(&self, out: &mut Vec<u8>);            // body: kind u8 | symbol_size u16 | total_symbols u32 | mode u8
    pub fn parse(body: &[u8]) -> Result<Ctrl, WireError>;
}
```
`mode`: 0 = fountain, 1 = ARQ.

---

## ut-impair — the bad link, on purpose

```rust
#[derive(Clone, Debug, PartialEq)]
pub struct LinkConfig {
    pub loss: f64,          // long-run random loss probability, 0.0..=1.0 (non-congestion loss)
    pub burst: f64,         // mean loss-burst length in packets; <= 1.0 means independent (Bernoulli)
    pub delay_us: u64,      // one-way propagation delay
    pub jitter_us: u64,     // extra delay uniform in [0, jitter_us]
    pub reorder: bool,      // if false, arrivals are forced monotonic (FIFO)
    pub rate_bps: u64,      // bottleneck rate; 0 = unlimited
    pub queue_bytes: usize, // drop-tail queue capacity; 0 = auto: max(2 * rate * delay * 2 / 8, 64 KiB)
    pub seed: u64,
}
impl Default for LinkConfig { /* loss 0, burst 1, delay 10 ms, jitter 0, reorder false, rate 0, queue 0, seed 1 */ }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason { Random, QueueFull, Outage }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate { Drop(DropReason), Deliver { at_us: u64 } }

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkStats {
    pub offered: u64, pub delivered: u64,
    pub dropped_random: u64, pub dropped_queue: u64, pub dropped_outage: u64,
    pub bytes_offered: u64, pub bytes_delivered: u64,
    pub last_queue_delay_us: u64,
}

pub struct LinkModel { /* private */ }
impl LinkModel {
    pub fn new(cfg: LinkConfig) -> Self;
    pub fn config(&self) -> &LinkConfig;
    /// Change parameters live; queue state and RNG continue.
    pub fn set_config(&mut self, cfg: LinkConfig);
    /// Extra loss probability `loss` applied to packets offered in [from_us, until_us) ("microwave").
    pub fn outage(&mut self, from_us: u64, until_us: u64, loss: f64);
    /// Decide the fate of a packet of `len` bytes offered at now_us. Deterministic for a given seed
    /// and sequence of calls.
    pub fn offer(&mut self, now_us: u64, len: usize) -> Fate;
    pub fn stats(&self) -> LinkStats;
}
```
Semantics of `offer`, in this order:
1. Bottleneck (if rate_bps > 0): queue delay = max(0, next_free - now). Bytes queued ≈
   queue_delay * rate / 8e6. If queued + len > queue capacity → `Drop(QueueFull)`. Otherwise
   depart = max(now, next_free) + len*8e6/rate; next_free = depart. (Unlimited: depart = now.)
2. Outage loss (if inside an outage interval): drop with the outage probability → `Drop(Outage)`.
   The packet has already consumed bottleneck time.
3. Random loss: Bernoulli(loss) if burst <= 1, else a two-state Gilbert channel with all packets lost
   in Bad, none in Good, P(Bad→Good) = 1/burst, P(Good→Bad) = loss / (burst * (1 - loss)) so the
   stationary loss equals `loss` → `Drop(Random)`.
4. Arrival = depart + delay + uniform[0, jitter]. If !reorder, arrival = max(arrival, last_arrival).
Use a small private PRNG (e.g. splitmix64/xorshift) seeded from cfg.seed; no ut-core dependency needed.

UDP relay (real sockets, used by `undertow relay` and the real-UDP demo mode):
```rust
pub struct Relay { /* private */ }
impl Relay {
    /// Listen on `listen`. Packets from a client go (impaired by `fwd`) to `upstream`; packets from
    /// upstream go back (impaired by `rev`) to the most recent client address.
    pub fn spawn(listen: std::net::SocketAddr, upstream: std::net::SocketAddr,
                 fwd: LinkConfig, rev: LinkConfig) -> std::io::Result<Relay>;
    pub fn local_addr(&self) -> std::net::SocketAddr;
    pub fn set_config(&self, fwd: LinkConfig, rev: LinkConfig);
    /// Microwave on the forward direction: extra loss for duration_us starting now.
    pub fn outage(&self, duration_us: u64, loss: f64);
    pub fn stats(&self) -> (LinkStats, LinkStats); // (fwd, rev)
    pub fn stop(self);
}
```
Implementation hint: one thread per socket receiving, one scheduler thread with a binary heap of
`(deliver_at_us, seq, dst, bytes)`; sleep until the next deadline (spin only for the last ~200 µs).
On Windows, `recv_from` can return `ConnectionReset` (WSAECONNRESET, os error 10054) after an
ICMP port-unreachable: **ignore that error and keep receiving.**

---

## ut-net — the protocol (sans-I/O), simulator and UDP driver

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { Fountain, Arq }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CcKind {
    /// Delivery-rate model (BBR-like) with CTCP-style delay backoff. Random loss never cuts the rate.
    Model,
    /// TCP-style AIMD (Reno-like): halves the window on loss. Used as the "normal internet" baseline.
    LossBased,
    /// Constant pacing rate.
    Fixed { rate_bps: u64 },
}

#[derive(Clone, Debug)]
pub struct Config {
    pub mode: Mode,
    pub cc: CcKind,
    pub symbol_size: usize,       // default 1200
    pub max_window: u32,          // default 1024 symbols
    pub initial_rate_bps: u64,    // default 2_000_000
    pub max_rate_bps: u64,        // default 1_000_000_000
    pub deadline_us: Option<u64>, // message mode: enables deadline repairs (fountain)
    pub stream_id: u16,           // default 0
    pub path_id: u8,              // default 0
}
impl Default for Config;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxKind { Source, Repair, Retransmit, Feedback, Ctrl }
#[derive(Clone, Copy, Debug)]
pub struct TxInfo { pub kind: TxKind, pub sym_idx: u32, pub win_len: u16, pub len: usize, pub pkt_seq: u32 }

#[derive(Clone, Copy, Debug, Default)]
pub struct SenderStats {
    pub packets_sent: u64, pub source_sent: u64, pub repair_sent: u64, pub retx_sent: u64,
    pub bytes_sent: u64, pub pacing_bps: u64, pub srtt_us: u64, pub min_rtt_us: u64,
    pub loss_est: f64, pub cwnd_pkts: u64, pub inflight_pkts: u64,
    pub acked_upto: u32, pub pushed: u32, pub dof_missing: u32,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct ReceiverStats {
    pub packets_recv: u64, pub innovative: u64, pub redundant: u64, pub lost_inferred: u64,
    pub bytes_delivered: u64, pub decoded_upto: u32, pub known_end: u32, pub dof_missing: u32,
    pub feedback_sent: u64, pub delivery_bps: u64,
}

pub struct Sender { /* private */ }
impl Sender {
    pub fn new(cfg: Config, now_us: u64) -> Self;
    /// True if a new source symbol fits in the window.
    pub fn can_push(&self) -> bool;
    /// Queue one application symbol (<= symbol_size bytes, zero-padded). Returns its index.
    pub fn push(&mut self, now_us: u64, symbol: &[u8]) -> u32;
    /// No more symbols will be pushed. The sender will send Ctrl Fin until acknowledged.
    pub fn finish(&mut self, now_us: u64);
    /// Feed a packet received from the receiver (Feedback or Ctrl). Malformed input is ignored.
    pub fn on_packet(&mut self, now_us: u64, pkt: &[u8]);
    /// If pacing allows, write the next packet into `out` (cleared first) and describe it.
    pub fn poll_transmit(&mut self, now_us: u64, out: &mut Vec<u8>) -> Option<TxInfo>;
    /// Absolute time at which poll_transmit may next produce a packet or a timer fires.
    pub fn next_wakeup(&self) -> Option<u64>;
    /// All pushed symbols are known delivered and finish() was called (Fin acknowledged).
    pub fn is_done(&self) -> bool;
    pub fn stats(&self) -> SenderStats;
}

pub struct Receiver { /* private */ }
#[derive(Clone, Copy, Debug)]
pub struct RxInfo { pub kind: TxKind, pub innovative: bool }
impl Receiver {
    pub fn new(cfg: Config, now_us: u64) -> Self;
    pub fn on_packet(&mut self, now_us: u64, pkt: &[u8]) -> Option<RxInfo>;
    /// Write a feedback/ctrl packet into `out` if one is due.
    pub fn poll_transmit(&mut self, now_us: u64, out: &mut Vec<u8>) -> bool;
    pub fn next_wakeup(&self) -> Option<u64>;
    /// Next in-order delivered symbol (symbol_size bytes).
    pub fn pop_delivered(&mut self) -> Option<(u32, Vec<u8>)>;
    /// Fin seen and every symbol before it delivered.
    pub fn is_finished(&self) -> bool;
    pub fn stats(&self) -> ReceiverStats;
}
```

### Recovery behaviour
**ARQ (the baseline):** receiver delivers in order and buffers out-of-order symbols; feedback carries
`decoded_upto` (cumulative) and SACK ranges. The sender marks a symbol lost when a symbol sent at
least 3 packets later has been SACKed, or when it is older than `srtt + 4*rttvar` (min 20 ms)
without acknowledgement; lost symbols are retransmitted (flag RETX) before new data. Receiver sends
feedback immediately (rate-limited to one per 1 ms) when it sees a gap, plus the normal schedule.

**Fountain:** source symbols are sent once, in order. Repairs cover the window
`[receiver decoded_upto (from feedback), encoder end)`, capped at `max_window`. Policy, in priority:
1. *Reactive:* on feedback with `dof_missing = d > 0`, compute repairs still in flight (sent with
   `pkt_seq > highest_seq` reported); send `max(0, d - in_flight_repairs) + ceil(0.5 + 2*sqrt(d))`
   fresh repairs (new seeds).
2. *Proactive:* after every `floor(1/r)` source packets send one repair, with
   `r = clamp(p + 2*sqrt(p*(1-p)/N) + burst_margin, 0, 0.4)`, where `p` is the EWMA loss rate over the
   last ~2 s from feedback, N the packets in that interval, burst_margin = 0.02 * (mean_burst - 1).
   **r = 0 when no loss was seen in the last 2 s** (clean link costs ~nothing).
3. *Deadline* (only if `deadline_us` set): if the oldest unsolved symbol's age + one-way delay
   estimate + 5 ms >= deadline, send max(1, mean burst) repairs immediately (flag DEADLINE).
4. *Tail probe:* when the source queue empties (or after finish) and symbols are unsolved, send 1–2
   repairs (flag TAIL) and repeat every ~srtt while `dof_missing > 0` or decoded_upto < pushed.
Repairs consume the same pacing budget as source packets (FEC must never hide congestion, RFC 9265).

### Congestion control
**Model:** delivery-rate samples from `Feedback.delivery_bps`; `btlbw` = windowed max over the last
max(10*srtt, 1 s); `rtprop` = windowed min RTT over 10 s (RTT sample = now - echo_tx_us - hold_us).
Startup gain 2.0 until btlbw stops growing 25% for 3 rounds, then drain one rtprop at gain 0.5,
then cycle gains [1.25, 0.75, 1, 1, 1, 1, 1, 1], one rtprop each. In-flight cap
= 2 * btlbw * rtprop + 4 packets, with in-flight ≈ last pkt_seq sent − highest_seq reported.
Delay backoff: if srtt > rtprop + max(5 ms, rtprop/4) for one srtt, multiply the pacing rate by
rtprop/srtt for the next srtt. Loss alone never reduces the rate. Floor 64 kbit/s, cap max_rate_bps.

**LossBased:** cwnd in packets, initial 10, slow start (+1 per acked packet) until ssthresh, then
+1/cwnd per acked packet. On a loss event (at most once per srtt): ssthresh = max(cwnd/2, 2),
cwnd = ssthresh. On timeout (nothing acknowledged for max(2*srtt, 200 ms) with data outstanding):
cwnd = 1 (slow start). Window-limited, paced at 1.25 * cwnd * mss / srtt.

**Pacing:** token bucket with depth max(2 packets, rate × 2 ms) so a 1 ms timer can keep up.

### Receiver feedback schedule
Every 16 data packets or 5 ms while data is arriving (whichever first), immediately on newly
detected loss (rate-limited 1/ms for ARQ, 1/2 ms for fountain), and every 50 ms while idle until
finished; after finishing, answer each Fin with FinAck.

### Application payload helpers (`ut_net::payload`)
```rust
/// Deterministic content for bulk symbol idx (so the receiver can verify every byte).
pub fn fill_bulk(idx: u32, buf: &mut [u8]);
pub fn check_bulk(idx: u32, buf: &[u8]) -> bool;
/// Message symbols start with msg_seq u32 | sent_us u64 (big-endian), then fill bytes.
pub fn write_msg(msg_seq: u32, sent_us: u64, buf: &mut [u8]);
pub fn read_msg(buf: &[u8]) -> Option<(u32, u64)>;
```

### Simulator (`ut_net::sim`) — virtual time, deterministic
```rust
pub enum Workload { Bulk { bytes: u64 }, Messages { hz: u32, size: usize, count: u32 } }
pub struct SimConfig {
    pub cfg: Config, pub fwd: ut_impair::LinkConfig, pub rev: ut_impair::LinkConfig,
    pub workload: Workload, pub max_time_us: u64,
}
#[derive(Clone, Debug, Default)]
pub struct SimResult {
    pub completed: bool, pub completion_us: u64, pub goodput_bps: f64,
    pub wire_bytes: u64, pub delivered_bytes: u64, pub overhead: f64, // wire/delivered - 1
    pub msg_latency_us: Vec<u64>, pub deadline_misses: u32, pub verified: bool,
    pub sender: SenderStats, pub receiver: ReceiverStats,
}
#[derive(Clone, Copy, Debug)]
pub struct PacketEvent {
    pub kind: TxKind, pub forward: bool, pub tx_us: u64, pub rx_us: Option<u64>, // None = dropped
    pub drop: Option<ut_impair::DropReason>, pub sym_idx: u32,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub now_us: u64, pub sender: SenderStats, pub receiver: ReceiverStats,
    pub link: ut_impair::LinkStats, pub delivered_bytes: u64, pub total_bytes: u64,
    pub last_msg_delivered: Option<u32>, pub last_msg_sent: Option<u32>,
    pub lat_p50_us: u64, pub lat_p99_us: u64,   // over messages delivered in the last 2 s
    pub deadline_misses: u32, pub stalls: u32,  // stall = gap > 100 ms between in-order deliveries while data pending
    pub last_delivery_us: u64, pub goodput_bps: f64, // recent (last 1 s)
    pub done: bool,
}
pub fn run(sc: &SimConfig) -> SimResult;
pub struct Sim { /* private */ }
impl Sim {
    pub fn new(sc: SimConfig) -> Self;
    pub fn now_us(&self) -> u64;
    /// Run the event loop until virtual time t_us.
    pub fn advance_to(&mut self, t_us: u64);
    pub fn set_link(&mut self, fwd: ut_impair::LinkConfig, rev: ut_impair::LinkConfig);
    pub fn outage(&mut self, duration_us: u64, loss: f64);
    pub fn snapshot(&self) -> Snapshot;
    /// Packet events since the last call (bounded buffer, newest kept, max 4096).
    pub fn drain_events(&mut self) -> Vec<PacketEvent>;
    pub fn is_done(&self) -> bool;
    pub fn result(&self) -> SimResult;
}
```
Messages workload: message k is created at k/hz seconds; if the sender's window is full it waits in
an application backlog (its latency still counts from creation). Latency = in-order delivery time −
creation time; a deadline miss is latency > `cfg.deadline_us` (if set, else 100 ms).

### UDP driver (`ut_net::udp`)
```rust
/// Drive a Sender over a UDP socket until done (or until `stop` returns true).
/// `next_symbol` fills the buffer with the next symbol and returns false at end of data.
pub fn run_sender(sock: &std::net::UdpSocket, peer: std::net::SocketAddr, sender: &mut Sender,
                  next_symbol: &mut dyn FnMut(&mut Vec<u8>) -> bool,
                  stop: &mut dyn FnMut(&Sender) -> bool) -> std::io::Result<()>;
/// Drive a Receiver until finished (or `stop`). Returns the peer address.
pub fn run_receiver(sock: &std::net::UdpSocket, receiver: &mut Receiver,
                    deliver: &mut dyn FnMut(u32, &[u8]),
                    stop: &mut dyn FnMut(&Receiver) -> bool) -> std::io::Result<std::net::SocketAddr>;
```
Poll with `set_read_timeout(min(next_wakeup - now, 1 ms))`; ignore `ConnectionReset` and
`WouldBlock`/`TimedOut`. Optionally enlarge SO_RCVBUF/SO_SNDBUF to 4 MiB via Winsock FFI.

---

## fountain (CLI)

```
undertow demo   [--port 8080] [--real]        live dashboard at http://127.0.0.1:PORT (sim by default)
undertow bench  [--quick] [--out FILE.csv]    A/B sweep in the simulator, prints a summary table
undertow send   FILE --to ADDR [--mode fountain|arq] [--cc model|loss|fixed:RATE]
undertow recv   --listen ADDR --out FILE
undertow relay  --listen ADDR --to ADDR [--loss PCT] [--burst N] [--delay MS] [--jitter MS] [--rate MBIT]
undertow probe  server --listen ADDR | client --to ADDR [--secs N] [--pps N]
undertow tunnel client --listen 127.0.0.1:1080 --server ADDR --key KEY
undertow tunnel server --listen ADDR --key KEY
undertow selftest                              quick simulator checks, prints PASS/FAIL
```
Argument parsing is hand-written (`args.rs`). Every command prints a short usage line on bad input.

### Demo dashboard protocol (between `dash.rs` and `assets/dash.html`)
`GET /` → the page. `GET /events` → `text/event-stream`, one `data: <json>\n\n` every 50 ms.
`POST /control` with a flat JSON body → `204`.

Two lanes run side by side under **identical** link settings and seeds:
- `normal`: `Mode::Arq` + `CcKind::LossBased` — "resend the lost one" (TCP-style).
- `fountain`: `Mode::Fountain` + `CcKind::Model` — "any K of N".
Each lane runs two independent simulations on identically configured links: a **stream**
(60 Hz messages, 1000 B, deadline 150 ms) and a **bulk** download (default 20 MB). Sims advance in
real time (virtual time pinned to wall clock). When both bulk downloads finish, they restart after
3 s.

Event JSON (every 50 ms):
```json
{
  "t": 12.34,
  "link": {"loss": 5.0, "burst": 3.0, "delay_ms": 25, "jitter_ms": 5, "rate_mbit": 20, "outage": false},
  "lanes": [
    {
      "id": "normal", "label": "Normal: resend the lost one",
      "stream": {"frame": 734, "sent": 741, "p50_ms": 31.0, "p99_ms": 210.0, "stalls": 12,
                 "miss_pct": 8.1, "since_ms": 16.0},
      "bulk": {"bytes": 3400000, "total": 20000000, "mbit": 7.9, "done": false, "secs": 3.4, "runs": 1},
      "rate_mbit": 9.8, "rtt_ms": 52.0, "overhead_pct": 4.1, "loss_pct": 5.0,
      "have": 61, "need": 64,
      "spark": [7.1, 7.9, 8.2],
      "ev": [{"k": "s", "tx": 12.301, "rx": 12.329}, {"k": "r", "tx": 12.302, "rx": null}]
    },
    { "id": "fountain", "label": "Fountain: any K of N", "...": "same fields" }
  ]
}
```
- `frame` = last message delivered in order (the receiver's view); `sent` = last created.
  The page draws a 60 fps moving object whose position comes only from `frame`, so a stall is visible.
- `since_ms` = time since the last in-order delivery.
- `have`/`need`: for fountain, `need` = unsolved symbols in window, `have` = pending equations;
  for normal, `need` = missing symbols, `have` = 0.
- `spark` = last 60 one-second goodput samples of the bulk download (Mbit/s).
- `ev` = up to 40 recent forward data packets of the bulk sim: `k` is `s` (source), `r` (repair),
  `t` (retransmit); `tx`/`rx` in the same seconds clock as `t`; `rx: null` = lost.
Control JSON: `{"loss":5,"burst":3,"delay_ms":25,"jitter_ms":5,"rate_mbit":20}` (any subset) applies
to both lanes; `{"action":"microwave"}` = 300 ms outage at 30% extra loss on both lanes;
`{"action":"restart"}` restarts all sims. Defaults: loss 3%, burst 2, delay 25 ms, jitter 3 ms,
rate 20 Mbit/s.

### Tunnel (crate `ut-tunnel`: `lib.rs`, `auth.rs`, more modules as needed)
`ut_tunnel::run_client(listen: SocketAddr, server: SocketAddr, key: &[u8]) -> std::io::Result<()>` and
`ut_tunnel::run_server(listen: SocketAddr, key: &[u8]) -> std::io::Result<()>` (both block forever,
serving connections). The `undertow tunnel ...` subcommands in the CLI call these.
SOCKS5 (no-auth method, CONNECT only, IPv4/IPv6/domain) on the client. Each TCP connection becomes
a pair of fountain streams (one per direction, distinct `stream_id`s) over one UDP socket. The
first record of the client→server stream carries the target address; the server answers with a
status record, then both sides relay bytes. Inside a stream, symbols carry records
`len u16 | bytes` (len 0 = padding to end of symbol); a partial symbol is flushed when no more
input is immediately available. Every UDP packet carries a 16-byte truncated HMAC-SHA256 tag over the
packet, keyed by `--key`; packets with a bad tag are dropped silently. `ut_tunnel::auth` implements SHA-256
and HMAC from scratch with RFC 4231 test vectors as unit tests. Payloads are authenticated, not
encrypted (apps' own TLS still protects HTTPS); the README must say so.
