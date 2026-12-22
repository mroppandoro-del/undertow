//! The live demo model: two lanes ("normal" = resend + TCP-style, "fountain" = coded + model),
//! each running a 60 Hz stream sim and a bulk download sim under identical link settings,
//! advanced in real time. Produces the event JSON consumed by assets/dash.html.
use ut_impair::LinkConfig;
use ut_net::multipath::{MultiSim, PathSpec};
use ut_net::sim::{Sim, SimConfig, Workload};
use ut_net::{CcKind, Config, Mode, TxKind};
use std::collections::VecDeque;
use std::fmt::Write;

const BULK_BYTES: u64 = 20_000_000;

#[derive(Clone, Copy)]
pub struct LinkParams { pub loss: f64, pub burst: f64, pub delay_ms: f64, pub jitter_ms: f64, pub rate_mbit: f64 }
impl Default for LinkParams { fn default() -> Self { LinkParams { loss: 3.0, burst: 2.0, delay_ms: 25.0, jitter_ms: 3.0, rate_mbit: 20.0 } } }

impl LinkParams {
    fn fwd(&self, seed: u64) -> LinkConfig {
        LinkConfig { loss: (self.loss / 100.0).clamp(0.0, 0.9), burst: self.burst.max(1.0), delay_us: (self.delay_ms * 1000.0) as u64,
            jitter_us: (self.jitter_ms * 1000.0) as u64, rate_bps: (self.rate_mbit.max(0.1) * 1e6) as u64, seed, ..Default::default() }
    }
    fn rev(&self, seed: u64) -> LinkConfig {
        LinkConfig { delay_us: (self.delay_ms * 1000.0) as u64, jitter_us: (self.jitter_ms * 1000.0) as u64, seed, ..Default::default() }
    }
}

struct Lane {
    id: &'static str,
    label: &'static str,
    mode: Mode,
    cc: CcKind,
    stream: Sim,
    stream_t0: u64,
    bulk: Sim,
    bulk_t0: u64,
    bulk_done_at: Option<u64>,
    runs: u32,
    spark: VecDeque<f64>,
    events: VecDeque<(char, f64, Option<f64>)>,
}

fn cfg(mode: Mode, cc: CcKind, stream: bool) -> Config {
    if stream { Config { mode, cc, symbol_size: 1000, deadline_us: Some(150_000), ..Default::default() } } else { Config { mode, cc, ..Default::default() } }
}

impl Lane {
    fn new(id: &'static str, label: &'static str, mode: Mode, cc: CcKind, p: &LinkParams, now: u64, run: u64) -> Lane {
        let mut l = Lane { id, label, mode, cc, stream: Self::stream_sim(mode, cc, p, run), stream_t0: now, bulk: Self::bulk_sim(mode, cc, p, run), bulk_t0: now,
            bulk_done_at: None, runs: 0, spark: VecDeque::new(), events: VecDeque::new() };
        l.stream_t0 = now;
        l
    }
    fn stream_sim(mode: Mode, cc: CcKind, p: &LinkParams, run: u64) -> Sim {
        Sim::new(SimConfig { cfg: cfg(mode, cc, true), fwd: p.fwd(11 + run), rev: p.rev(12 + run), workload: Workload::Messages { hz: 60, size: 1000, count: 2_000_000_000 }, max_time_us: u64::MAX })
    }
    fn bulk_sim(mode: Mode, cc: CcKind, p: &LinkParams, run: u64) -> Sim {
        Sim::new(SimConfig { cfg: cfg(mode, cc, false), fwd: p.fwd(21 + run), rev: p.rev(22 + run), workload: Workload::Bulk { bytes: BULK_BYTES }, max_time_us: u64::MAX })
    }
    fn set_link(&mut self, p: &LinkParams) {
        self.stream.set_link(p.fwd(11), p.rev(12));
        self.bulk.set_link(p.fwd(21), p.rev(22));
    }
}

/// The "two routes" panel: a download over Wi-Fi + phone at once, racing a Wi-Fi-only one.
/// The Wi-Fi route can be unplugged live.
struct Multi {
    both: MultiSim,
    wifi_only: MultiSim,
    t0: u64,
    wifi_up: bool,
    runs: u32,
    done_at: Option<u64>,
    last_sent: Vec<u64>,
    route_mbit: Vec<f64>,
    last_rate_at: u64,
}

fn wifi_route() -> PathSpec {
    PathSpec { fwd: LinkConfig { loss: 0.03, burst: 2.0, delay_us: 25_000, jitter_us: 3_000, rate_bps: 20_000_000, seed: 31, ..Default::default() },
        rev: LinkConfig { delay_us: 25_000, jitter_us: 3_000, seed: 32, ..Default::default() }, cut_at_us: None }
}
fn phone_route() -> PathSpec {
    PathSpec { fwd: LinkConfig { loss: 0.01, delay_us: 45_000, jitter_us: 5_000, rate_bps: 10_000_000, seed: 33, ..Default::default() },
        rev: LinkConfig { delay_us: 45_000, jitter_us: 5_000, seed: 34, ..Default::default() }, cut_at_us: None }
}

impl Multi {
    fn new(now: u64, wifi_up: bool, runs: u32) -> Multi {
        let cfg = Config { mode: Mode::Fountain, cc: CcKind::Model, ..Default::default() };
        let mut both = MultiSim::new(cfg.clone(), &[wifi_route(), phone_route()], BULK_BYTES);
        let mut wifi_only = MultiSim::new(cfg, &[wifi_route()], BULK_BYTES);
        both.set_path_down(0, !wifi_up);
        wifi_only.set_path_down(0, !wifi_up);
        Multi { both, wifi_only, t0: now, wifi_up, runs, done_at: None, last_sent: vec![0, 0], route_mbit: vec![0.0, 0.0], last_rate_at: now }
    }
    fn tick(&mut self, now: u64) {
        let t = now - self.t0;
        self.both.advance_to(t);
        self.wifi_only.advance_to(t);
        if now - self.last_rate_at >= 500_000 {
            let snap = self.both.snapshot();
            let dt = (now - self.last_rate_at) as f64 / 1e6;
            for (i, p) in snap.paths.iter().enumerate() {
                self.route_mbit[i] = (p.2 - self.last_sent[i]) as f64 * 1252.0 * 8.0 / dt / 1e6;
                self.last_sent[i] = p.2;
            }
            self.last_rate_at = now;
        }
        if self.both.is_done() && self.done_at.is_none() { self.done_at = Some(now); self.runs += 1; }
        if self.done_at.is_some_and(|d| now - d > 4_000_000) { *self = Multi::new(now, self.wifi_up, self.runs); }
    }
    fn set_wifi(&mut self, up: bool) {
        self.wifi_up = up;
        self.both.set_path_down(0, !up);
        self.wifi_only.set_path_down(0, !up);
    }
    fn json(&self, now: u64, s: &mut String) {
        let dl = |m: &MultiSim, s: &mut String, runs: Option<u32>| {
            let sn = m.snapshot();
            let secs = if sn.done { m.result().completion_us as f64 / 1e6 } else { (now - self.t0) as f64 / 1e6 };
            let mbit = if secs > 0.0 { sn.delivered_bytes as f64 * 8.0 / secs / 1e6 } else { 0.0 };
            let _ = write!(s, "{{\"bytes\":{},\"total\":{},\"mbit\":{:.2},\"done\":{},\"secs\":{:.2}", sn.delivered_bytes, sn.total_bytes, mbit, sn.done, secs);
            if let Some(r) = runs { let _ = write!(s, ",\"runs\":{r}"); }
            s.push('}');
        };
        let snap = self.both.snapshot();
        let total: f64 = self.route_mbit.iter().sum::<f64>().max(1e-9);
        let _ = write!(s, ",\"multi\":{{\"wifi_up\":{},\"routes\":[", self.wifi_up);
        for (i, name) in ["Wi-Fi", "Phone"].iter().enumerate() {
            if i > 0 { s.push(','); }
            let (up, alive, _) = snap.paths.get(i).copied().unwrap_or((true, true, 0));
            let _ = write!(s, "{{\"name\":\"{name}\",\"up\":{up},\"alive\":{alive},\"mbit\":{:.2},\"share\":{:.3}}}", self.route_mbit[i], self.route_mbit[i] / total);
        }
        s.push_str("],\"both\":");
        dl(&self.both, s, Some(self.runs));
        s.push_str(",\"wifi_only\":");
        dl(&self.wifi_only, s, None);
        s.push('}');
    }
}

pub struct Demo {
    params: LinkParams,
    lanes: Vec<Lane>,
    multi: Multi,
    outage_until: u64,
    last_spark_at: u64,
    restart_n: u64,
}

impl Demo {
    pub fn new(now: u64) -> Demo {
        let p = LinkParams::default();
        Demo { lanes: Self::make_lanes(&p, now, 0), params: p, outage_until: 0, last_spark_at: now, restart_n: 0, multi: Multi::new(now, true, 0) }
    }
    fn make_lanes(p: &LinkParams, now: u64, run: u64) -> Vec<Lane> {
        vec![
            Lane::new("normal", "Normal: resend the lost one", Mode::Arq, CcKind::LossBased, p, now, run),
            Lane::new("fountain", "Fountain: any K of N", Mode::Fountain, CcKind::Model, p, now, run),
        ]
    }

    /// Apply a flat JSON control body.
    pub fn control(&mut self, body: &str, now: u64) {
        let num = |k: &str| -> Option<f64> {
            let i = body.find(&format!("\"{k}\""))?;
            let rest = body[i + k.len() + 2..].trim_start().strip_prefix(':')?.trim_start();
            let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == '+')).unwrap_or(rest.len());
            rest[..end].parse().ok().filter(|v: &f64| v.is_finite())
        };
        let mut changed = false;
        let p = &mut self.params;
        if let Some(v) = num("loss") { p.loss = v.clamp(0.0, 90.0); changed = true; }
        if let Some(v) = num("burst") { p.burst = v.clamp(1.0, 50.0); changed = true; }
        if let Some(v) = num("delay_ms") { p.delay_ms = v.clamp(0.0, 1000.0); changed = true; }
        if let Some(v) = num("jitter_ms") { p.jitter_ms = v.clamp(0.0, 500.0); changed = true; }
        if let Some(v) = num("rate_mbit") { p.rate_mbit = v.clamp(0.1, 1000.0); changed = true; }
        if changed { let p = self.params; for l in &mut self.lanes { l.set_link(&p); } }
        if body.contains("\"microwave\"") {
            self.outage_until = now + 300_000;
            for l in &mut self.lanes { l.stream.outage(300_000, 0.3); l.bulk.outage(300_000, 0.3); }
        }
        if body.contains("\"unplug\"") { let up = self.multi.wifi_up; self.multi.set_wifi(!up); }
        if body.contains("\"restart\"") {
            self.multi = Multi::new(now, self.multi.wifi_up, 0);
            self.restart_n += 1;
            self.lanes = Self::make_lanes(&self.params, now, self.restart_n * 1000);
        }
    }

    /// Advance every sim to wall-clock `now` (µs since demo start).
    pub fn tick(&mut self, now: u64) {
        let spark_due = now.saturating_sub(self.last_spark_at) >= 1_000_000;
        if spark_due { self.last_spark_at = now; }
        for l in &mut self.lanes {
            l.stream.advance_to(now - l.stream_t0);
            if l.bulk_done_at.is_none() {
                l.bulk.advance_to(now - l.bulk_t0);
                for e in l.bulk.drain_events() {
                    if !e.forward { continue; }
                    let k = match e.kind { TxKind::Source => 's', TxKind::Repair => 'r', TxKind::Retransmit => 't', _ => continue };
                    let base = l.bulk_t0 as f64;
                    l.events.push_back((k, (base + e.tx_us as f64) / 1e6, e.rx_us.map(|r| (base + r as f64) / 1e6)));
                    if l.events.len() > 40 { l.events.pop_front(); }
                }
                if l.bulk.is_done() { l.bulk_done_at = Some(now); l.runs += 1; }
            }
            if spark_due {
                let g = if l.bulk_done_at.is_some() { 0.0 } else { l.bulk.snapshot().goodput_bps / 1e6 };
                l.spark.push_back(g);
                if l.spark.len() > 60 { l.spark.pop_front(); }
            }
        }
        self.multi.tick(now);
        // Restart the downloads 3 s after both have finished.
        let all_done = self.lanes.iter().all(|l| l.bulk_done_at.is_some());
        let last = self.lanes.iter().filter_map(|l| l.bulk_done_at).max().unwrap_or(0);
        if all_done && now - last > 3_000_000 {
            self.restart_n += 1;
            let p = self.params;
            for l in &mut self.lanes {
                l.bulk = Lane::bulk_sim(l.mode, l.cc, &p, self.restart_n * 1000);
                l.bulk_t0 = now;
                l.bulk_done_at = None;
                l.events.clear();
            }
        }
    }

    /// The event JSON (schema in SPEC.md).
    pub fn json(&self, now: u64) -> String {
        let p = &self.params;
        let mut s = String::with_capacity(4096);
        let _ = write!(s, "{{\"t\":{:.3},\"link\":{{\"loss\":{},\"burst\":{},\"delay_ms\":{},\"jitter_ms\":{},\"rate_mbit\":{},\"outage\":{}}},\"lanes\":[",
            now as f64 / 1e6, p.loss, p.burst, p.delay_ms, p.jitter_ms, p.rate_mbit, now < self.outage_until);
        for (i, l) in self.lanes.iter().enumerate() {
            if i > 0 { s.push(','); }
            let st = l.stream.snapshot();
            let bk = l.bulk.snapshot();
            let delivered = st.receiver.decoded_upto.max(1) as f64;
            let since = (l.stream.now_us().saturating_sub(st.last_delivery_us)) as f64 / 1000.0;
            let secs = match l.bulk_done_at { Some(_) => l.bulk.result().completion_us as f64 / 1e6, None => (now - l.bulk_t0) as f64 / 1e6 };
            let bytes = if l.bulk_done_at.is_some() { BULK_BYTES } else { bk.delivered_bytes };
            let mbit = if secs > 0.0 { bytes as f64 * 8.0 / secs / 1e6 } else { 0.0 };
            let ovh = if bk.delivered_bytes > 0 { (bk.sender.bytes_sent as f64 / bk.delivered_bytes as f64 - 1.0) * 100.0 } else { 0.0 };
            let lk = bk.link;
            let lost = lk.dropped_random + lk.dropped_outage + lk.dropped_queue;
            let loss_pct = if lk.offered > 0 { lost as f64 * 100.0 / lk.offered as f64 } else { 0.0 };
            let window = bk.receiver.known_end.saturating_sub(bk.receiver.decoded_upto);
            let (have, need) = match l.mode { Mode::Fountain => (window.saturating_sub(bk.receiver.dof_missing), window), Mode::Arq => (0, bk.receiver.dof_missing) };
            let opt = |v: Option<u32>| v.map(|x| x.to_string()).unwrap_or_else(|| "null".into());
            let _ = write!(s, "{{\"id\":\"{}\",\"label\":\"{}\",\"stream\":{{\"frame\":{},\"sent\":{},\"p50_ms\":{:.1},\"p99_ms\":{:.1},\"stalls\":{},\"miss_pct\":{:.2},\"since_ms\":{:.1}}},",
                l.id, l.label, opt(st.last_msg_delivered), opt(st.last_msg_sent), st.lat_p50_us as f64 / 1000.0, st.lat_p99_us as f64 / 1000.0, st.stalls,
                st.deadline_misses as f64 * 100.0 / delivered, since);
            let _ = write!(s, "\"bulk\":{{\"bytes\":{},\"total\":{},\"mbit\":{:.2},\"done\":{},\"secs\":{:.2},\"runs\":{}}},", bytes, BULK_BYTES, mbit, l.bulk_done_at.is_some(), secs, l.runs);
            let _ = write!(s, "\"rate_mbit\":{:.2},\"rtt_ms\":{:.1},\"overhead_pct\":{:.1},\"loss_pct\":{:.1},\"have\":{},\"need\":{},\"spark\":[",
                bk.sender.pacing_bps as f64 / 1e6, bk.sender.srtt_us as f64 / 1000.0, ovh, loss_pct, have, need);
            for (j, v) in l.spark.iter().enumerate() { if j > 0 { s.push(','); } let _ = write!(s, "{:.2}", v); }
            s.push_str("],\"ev\":[");
            for (j, (k, tx, rx)) in l.events.iter().enumerate() {
                if j > 0 { s.push(','); }
                match rx { Some(r) => { let _ = write!(s, "{{\"k\":\"{k}\",\"tx\":{tx:.4},\"rx\":{r:.4}}}"); }, None => { let _ = write!(s, "{{\"k\":\"{k}\",\"tx\":{tx:.4},\"rx\":null}}"); } }
            }
            s.push_str("]}");
        }
        s.push(']');
        self.multi.json(now, &mut s);
        s.push('}');
        s
    }
}
