//! Lag shield: keeps big transfers just below the point where the line starts queueing or
//! dropping, so everything small (page loads, games, calls) stays quick while they run.
//!
//! While something big is moving through the proxy, a tiny probe (one TCP handshake) measures
//! delay a few times a second. If probes slow down or vanish, bulk transfers are eased back;
//! while they stay quick, bulk speeds up again. Only bulk is ever slowed: the first part of
//! every transfer, and anything slow or bursty, passes untouched. With nothing big running it
//! sends no probes and does nothing.

use std::collections::VecDeque;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// A transfer counts as bulk once it has moved this much without a pause.
const BULK_AFTER: u64 = 512 * 1024;
const PAUSE: Duration = Duration::from_secs(2);
/// Below this total bulk rate the line isn't being filled by us, so there is nothing to shield.
const ACTIVE_BPS: f64 = 1_500_000.0;
const STEP: Duration = Duration::from_millis(200);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// One direction (down or up): the shared pace of all bulk transfers.
#[derive(Default)]
struct Lane { bytes: AtomicU64, bulk: AtomicU64, limit_bps: AtomicU64, next: Mutex<Option<Instant>> }

impl Lane {
    /// Account `n` bulk bytes and wait for their turn if a limit is set.
    fn pace(&self, n: usize) {
        self.bulk.fetch_add(n as u64, Relaxed);
        let limit = self.limit_bps.load(Relaxed);
        if limit == 0 { return; }
        let wait = {
            let mut next = self.next.lock().unwrap();
            let now = Instant::now();
            let at = next.filter(|t| *t > now).unwrap_or(now);
            *next = Some(at + Duration::from_secs_f64(n as f64 * 8.0 / limit as f64));
            at - now
        };
        if !wait.is_zero() { std::thread::sleep(wait); }
    }
}

/// Decides the bulk limit from probe results. Pure, so it can be tested without a network.
struct Control { base_ms: f64, recent: VecDeque<Option<f64>>, limit: f64, best: f64, last_cut: f64 }

impl Control {
    fn new() -> Self { Control { base_ms: f64::MAX, recent: VecDeque::new(), limit: 0.0, best: 0.0, last_cut: -10.0 } }
    fn probe(&mut self, rtt_ms: Option<f64>) {
        if let Some(r) = rtt_ms { self.base_ms = if self.base_ms == f64::MAX { r } else { r.min(self.base_ms * 1.001) }; }
        self.recent.push_back(rtt_ms);
        if self.recent.len() > 15 { self.recent.pop_front(); }
    }
    fn congested(&self) -> bool {
        // One lost probe is ordinary bad luck (Wi-Fi); two within about three seconds is a full line.
        if self.recent.iter().filter(|p| p.is_none()).count() >= 2 { return true; }
        let mut v: Vec<f64> = self.recent.iter().rev().take(3).flatten().copied().collect();
        v.sort_by(|a, b| a.total_cmp(b));
        v.len() == 3 && v[1] > self.base_ms + self.base_ms.clamp(40.0, 100.0)
    }
    /// One step at `now` seconds with `rate` bit/s of bulk moving. Returns the limit (0 = none).
    fn step(&mut self, now: f64, rate: f64) -> f64 {
        if rate < ACTIVE_BPS && self.limit == 0.0 { return 0.0; }
        self.best = (self.best * 0.9998).max(rate);
        if self.congested() {
            if now - self.last_cut >= 0.8 {
                self.last_cut = now;
                self.recent.clear(); // judge the new pace on new probes
                let from = if self.limit > 0.0 { self.limit.min(rate.max(ACTIVE_BPS)) } else { rate };
                // Never below 70% of what the line has shown: if that doesn't cure the delay,
                // the cause isn't us and slowing down further would only waste speed.
                self.limit = (from * 0.9).max(self.best * 0.7).max(ACTIVE_BPS);
            }
        } else if self.limit > 0.0 && rate > self.limit * 0.8 && now - self.last_cut > 1.0 {
            self.limit *= 1.003;
        }
        self.limit
    }
}

/// Shared by every connection of the proxy.
#[derive(Default)]
pub struct Shield { down: Lane, up: Lane, last_probe_us: AtomicU64, idle_us: AtomicU64, enabled: std::sync::atomic::AtomicBool, bulk_active: std::sync::atomic::AtomicBool }

/// Per-transfer state: tells bulk from interactive.
pub struct Meter<'a> { lane: &'a Lane, moved: u64, last: Instant }

impl Shield {
    pub fn new(enabled: bool) -> Arc<Shield> {
        let s = Arc::new(Shield::default());
        s.enabled.store(enabled, Relaxed);
        let s2 = s.clone();
        std::thread::spawn(move || s2.control()); // switched off, it still watches but never holds back
        s
    }
    pub fn meter(&self, down: bool) -> Meter<'_> { Meter { lane: if down { &self.down } else { &self.up }, moved: 0, last: Instant::now() } }
    /// Something big is moving, so packets may be getting lost right now.
    pub fn busy(&self) -> bool {
        static FORCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new(); // for the lab test
        *FORCED.get_or_init(|| std::env::var_os("UNDERTOW_BUSY").is_some()) || self.bulk_active.load(Relaxed)
    }
    pub fn totals(&self) -> (u64, u64) { (self.down.bytes.load(Relaxed), self.up.bytes.load(Relaxed)) }
    /// (current limit down in bit/s or 0, last probe ms, quiet-line ms).
    pub fn status(&self) -> (u64, f64, f64) { (self.down.limit_bps.load(Relaxed), self.last_probe_us.load(Relaxed) as f64 / 1e3, self.idle_us.load(Relaxed) as f64 / 1e3) }

    fn control(&self) {
        let target: SocketAddr = ([1, 1, 1, 1], 443).into();
        let (tx, rx) = mpsc::channel::<Option<f64>>();
        let mut c = [Control::new(), Control::new()];
        let mut seen = [0u64; 2];
        let mut rates = [0f64; 2];
        let (t0, mut last) = (Instant::now(), Instant::now());
        let mut quiet_since = Instant::now();
        let probe = |tx: &mpsc::Sender<Option<f64>>| { let tx = tx.clone(); std::thread::spawn(move || {
            let t = Instant::now();
            let _ = tx.send(TcpStream::connect_timeout(&target, PROBE_TIMEOUT).ok().map(|_| t.elapsed().as_secs_f64() * 1e3));
        }); };
        probe(&tx); // the quiet-line delay, before anything big starts
        loop {
            std::thread::sleep(STEP);
            let dt = last.elapsed().as_secs_f64().max(0.01);
            last = Instant::now();
            for (i, lane) in [&self.down, &self.up].into_iter().enumerate() {
                let b = lane.bulk.load(Relaxed);
                rates[i] = 0.6 * rates[i] + 0.4 * (b - seen[i]) as f64 * 8.0 / dt;
                seen[i] = b;
            }
            while let Ok(p) = rx.try_recv() {
                for x in &mut c { x.probe(p); }
                self.last_probe_us.store(p.map_or(PROBE_TIMEOUT.as_micros() as u64, |ms| (ms * 1e3) as u64), Relaxed);
                if c[0].base_ms < f64::MAX { self.idle_us.store((c[0].base_ms * 1e3) as u64, Relaxed); }
            }
            if rates.iter().any(|r| *r > ACTIVE_BPS) { quiet_since = Instant::now(); }
            self.bulk_active.store(quiet_since.elapsed() < Duration::from_secs(3) && t0.elapsed() > Duration::from_secs(3) || rates.iter().any(|r| *r > ACTIVE_BPS), Relaxed);
            if quiet_since.elapsed() > Duration::from_secs(3) {
                for (x, lane) in c.iter_mut().zip([&self.down, &self.up]) { x.limit = 0.0; x.best = 0.0; x.recent.clear(); lane.limit_bps.store(0, Relaxed); }
                continue;
            }
            probe(&tx);
            for (i, lane) in [&self.down, &self.up].into_iter().enumerate() {
                let limit = c[i].step(t0.elapsed().as_secs_f64(), rates[i]) as u64;
                lane.limit_bps.store(if self.enabled.load(Relaxed) { limit } else { 0 }, Relaxed);
                if i == 0 && std::env::var_os("UNDERTOW_LOG").is_some() { eprintln!("{:.1}s rate {:.0} limit {:.0} base {:.0} recent {:?}", t0.elapsed().as_secs_f64(), rates[0] / 1e6, c[0].limit / 1e6, c[0].base_ms, c[0].recent.back()); }
            }
        }
    }
}

impl Meter<'_> {
    /// Call for every chunk moved; waits when this transfer is bulk and bulk is being held back.
    pub fn moved(&mut self, n: usize) {
        self.lane.bytes.fetch_add(n as u64, Relaxed);
        if self.last.elapsed() > PAUSE { self.moved = 0; }
        self.moved += n as u64;
        if self.moved > BULK_AFTER { self.lane.pace(n); }
        self.last = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 50 Mbit/s line with a 200 ms buffer, filled by bulk: the control must drain the queue
    /// and still use most of the line.
    #[test]
    fn drains_the_queue_and_keeps_most_of_the_speed() {
        let (cap, base) = (50e6, 30.0);
        for shielded in [false, true] {
            let mut c = Control::new();
            c.probe(Some(base));
            let (mut queue_ms, mut t, mut lag, mut sent) = (0f64, 0.0, vec![], 0.0);
            for _ in 0..300 {
                t += 0.2;
                let limit = if shielded { c.limit } else { 0.0 };
                let offered = if limit > 0.0 { limit } else { cap * 1.3 };
                queue_ms = (queue_ms + (offered / cap - 1.0) * 200.0).clamp(0.0, 200.0);
                let rate = if queue_ms > 0.0 { cap } else { offered };
                c.probe(Some(base + queue_ms));
                c.step(t, rate);
                if t > 10.0 { lag.push(queue_ms); sent += rate; }
            }
            let (avg, used) = (lag.iter().sum::<f64>() / lag.len() as f64, sent / lag.len() as f64 / cap);
            println!("shield {shielded}: added delay {avg:.0} ms, line used {:.0}%", used * 100.0);
            if shielded { assert!(avg < 60.0 && used > 0.8, "{avg} {used}"); } else { assert!(avg > 150.0); }
        }
    }

    #[test]
    fn never_strangles_when_the_delay_is_not_ours() {
        let mut c = Control::new();
        c.probe(Some(20.0));
        for k in 0..200 { c.probe(Some(300.0)); let r = if c.limit > 0.0 { c.limit } else { 40e6 }; c.step(k as f64 * 0.2, r); }
        assert!(c.limit >= 40e6 * 0.65, "{}", c.limit);
    }
}
