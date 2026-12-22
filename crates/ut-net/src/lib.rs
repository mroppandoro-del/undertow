//! ut-net: Undertow's protocol as sans-I/O state machines (Sender, Receiver), its congestion
//! controllers, a deterministic virtual-time simulator, and a UDP driver.
pub mod cc;
pub mod multipath;
pub mod payload;
mod receiver;
mod sender;
pub mod sim;
pub mod udp;

pub use receiver::Receiver;
pub use sender::Sender;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { Fountain, Arq }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CcKind {
    /// Delivery-rate model (BBR-like) with CTCP-style delay backoff. Random loss never cuts the rate.
    Model,
    /// TCP-style AIMD (Reno-like): halves the window on loss.
    LossBased,
    /// Constant pacing rate.
    Fixed { rate_bps: u64 },
}

#[derive(Clone, Debug)]
pub struct Config {
    pub mode: Mode,
    pub cc: CcKind,
    pub symbol_size: usize,
    pub max_window: u32,
    pub initial_rate_bps: u64,
    pub max_rate_bps: u64,
    pub deadline_us: Option<u64>,
    pub stream_id: u16,
    pub path_id: u8,
}
impl Default for Config {
    fn default() -> Self {
        Config {
            mode: Mode::Fountain,
            cc: CcKind::Model,
            symbol_size: 1200,
            max_window: 1024,
            initial_rate_bps: 2_000_000,
            max_rate_bps: 1_000_000_000,
            deadline_us: None,
            stream_id: 0,
            path_id: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxKind { Source, Repair, Retransmit, Feedback, Ctrl }

#[derive(Clone, Copy, Debug)]
pub struct TxInfo { pub kind: TxKind, pub sym_idx: u32, pub win_len: u16, pub len: usize, pub pkt_seq: u32 }

#[derive(Clone, Copy, Debug)]
pub struct RxInfo { pub kind: TxKind, pub innovative: bool }

#[derive(Clone, Copy, Debug, Default)]
pub struct SenderStats {
    pub packets_sent: u64,
    pub source_sent: u64,
    pub repair_sent: u64,
    pub retx_sent: u64,
    pub bytes_sent: u64,
    pub pacing_bps: u64,
    pub srtt_us: u64,
    pub min_rtt_us: u64,
    pub loss_est: f64,
    pub cwnd_pkts: u64,
    pub inflight_pkts: u64,
    pub acked_upto: u32,
    pub pushed: u32,
    pub dof_missing: u32,
    /// Repairs by reason: [reactive, proactive, timeout, spare-capacity, deadline].
    pub repair_why: [u64; 5],
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ReceiverStats {
    pub packets_recv: u64,
    pub innovative: u64,
    pub redundant: u64,
    pub lost_inferred: u64,
    pub bytes_delivered: u64,
    pub decoded_upto: u32,
    pub known_end: u32,
    pub dof_missing: u32,
    pub feedback_sent: u64,
    pub delivery_bps: u64,
}
