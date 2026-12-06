//! Seeded deterministic slowness injection for stress testing (`MICROSCOPE_TEST_DELAY_SEED`).
//!
//! When `MICROSCOPE_TEST_DELAY_SEED` is unset (normal runs and production), every
//! seam performs a single relaxed `OnceLock` check and returns immediately with
//! zero overhead. When set to a decimal or `0x`-prefixed `u64` seed, each call
//! draws a deterministic micro-delay (0..12ms) to surface scheduling races under
//! reproducible slowness without needing external CPU burners.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const ENV: &str = "MICROSCOPE_TEST_DELAY_SEED";
const MAX_DELAY_US: u64 = 12_000;

static STATE: OnceLock<Option<AtomicU64>> = OnceLock::new();

fn state() -> Option<&'static AtomicU64> {
    STATE
        .get_or_init(|| {
            let raw = std::env::var(ENV).ok()?;
            let trimmed = raw.trim();
            let seed = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .map_or_else(
                    || trimmed.parse::<u64>().ok(),
                    |hex| u64::from_str_radix(hex, 16).ok(),
                )?;
            Some(AtomicU64::new(seed.max(1)))
        })
        .as_ref()
}

fn next_delay_from(counter: &AtomicU64, tag: u64) -> Option<Duration> {
    let mut prev = counter.load(Ordering::Relaxed);
    let next = loop {
        let mut x = prev ^ tag.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let candidate = x.max(1);
        match counter.compare_exchange_weak(prev, candidate, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break candidate,
            Err(actual) => prev = actual,
        }
    };

    // Inject a delay on ~25% of seam crossings so slowness is uneven and bursty.
    if next & 3 != 0 {
        return None;
    }
    Some(Duration::from_micros((next >> 2) % MAX_DELAY_US))
}

/// Returns the deterministic delay for `tag`, or `None` when `MICROSCOPE_TEST_DELAY_SEED` is unset.
#[must_use]
pub fn next_delay(tag: u64) -> Option<Duration> {
    next_delay_from(state()?, tag)
}

/// Synchronously sleeps for the seeded delay at `tag`, or returns immediately when disabled.
pub fn maybe_pause(tag: u64) {
    if let Some(delay) = next_delay(tag)
        && !delay.is_zero()
    {
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_sequence_is_deterministic_and_bounded() {
        let a = AtomicU64::new(0xdead_beef_cafe_babe);
        let b = AtomicU64::new(0xdead_beef_cafe_babe);
        let seq_a: Vec<Option<Duration>> = (0..64).map(|tag| next_delay_from(&a, tag)).collect();
        let seq_b: Vec<Option<Duration>> = (0..64).map(|tag| next_delay_from(&b, tag)).collect();
        assert_eq!(seq_a, seq_b);
        assert!(seq_a.iter().any(Option::is_some));
        for delay in seq_a.into_iter().flatten() {
            assert!(delay < Duration::from_micros(MAX_DELAY_US));
        }
    }
}
