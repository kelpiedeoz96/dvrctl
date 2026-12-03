//! Reconnection policy (pure logic, no GTK): growing delays between attempts and detection of
//! streams that stay connected but stop delivering frames.

use std::time::{Duration, Instant};

/// A stream that delivers no new frame for this long is considered frozen.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Delays between reconnection attempts: 2, 4, 8, 16, 30, 30… seconds.
#[derive(Debug, Default, Clone)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    pub const MAX: Duration = Duration::from_secs(30);

    /// Delay before the next attempt (and counts this failure).
    pub fn next_delay(&mut self) -> Duration {
        let secs = 2u64.saturating_mul(1 << self.failures.min(5));
        self.failures = self.failures.saturating_add(1);
        Duration::from_secs(secs).min(Self::MAX)
    }

    /// Number of failures since the last success.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

/// Watches a frame counter; reports a stall when it has not moved for `limit`.
#[derive(Debug, Clone)]
pub struct StallDetector {
    last_frames: u64,
    last_change: Instant,
}

impl StallDetector {
    pub fn new(frames: u64, now: Instant) -> Self {
        StallDetector { last_frames: frames, last_change: now }
    }

    pub fn is_stalled(&mut self, frames: u64, now: Instant, limit: Duration) -> bool {
        if frames != self.last_frames {
            self.last_frames = frames;
            self.last_change = now;
            return false;
        }
        now.duration_since(self.last_change) >= limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_sequence() {
        let mut b = Backoff::default();
        let secs: Vec<u64> = (0..7).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(secs, vec![2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(b.failures(), 7);
        b.reset();
        assert_eq!(b.next_delay().as_secs(), 2);
        // Never overflows, however long it keeps failing.
        let mut b = Backoff { failures: u32::MAX - 1 };
        assert_eq!(b.next_delay(), Backoff::MAX);
        assert_eq!(b.next_delay(), Backoff::MAX);
    }

    #[test]
    fn stall_detection() {
        let t0 = Instant::now();
        let limit = Duration::from_secs(10);
        let mut s = StallDetector::new(100, t0);
        assert!(!s.is_stalled(100, t0 + Duration::from_secs(9), limit));
        assert!(s.is_stalled(100, t0 + Duration::from_secs(10), limit));
        // Frames moving again: the clock restarts.
        assert!(!s.is_stalled(101, t0 + Duration::from_secs(11), limit));
        assert!(!s.is_stalled(101, t0 + Duration::from_secs(20), limit));
        assert!(s.is_stalled(101, t0 + Duration::from_secs(21), limit));
    }
}
