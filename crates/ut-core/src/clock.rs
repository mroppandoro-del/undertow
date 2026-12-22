//! Monotonic microsecond clock.
//!
//! This is the only place in ut-core that reads the system clock. Sans-I/O state machines take
//! `now_us` as a parameter instead, so the simulator can run them in virtual time.

use std::sync::OnceLock;
use std::time::Instant;

static EPOCH: OnceLock<Instant> = OnceLock::new();

/// Monotonic microseconds since the first call in this process.
pub fn now_us() -> u64 {
    let epoch = EPOCH.get_or_init(Instant::now);
    // u64 microseconds covers ~584,000 years; saturate rather than wrap just in case.
    u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_and_starts_near_zero() {
        let a = now_us();
        let b = now_us();
        assert!(b >= a);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let c = now_us();
        assert!(c >= b + 1_000, "clock advanced only {} us", c - b);
    }
}
