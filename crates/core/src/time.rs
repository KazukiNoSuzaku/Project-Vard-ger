//! Deterministic monotonic timestamps.
//!
//! Contracts carry [`Timestamp`] instead of `std::time::Instant` so that tests can
//! script exact timings (e.g. the double-Escape window) without sleeping.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Monotonic time in microseconds since an arbitrary, backend-chosen origin
/// (typically process start). Only differences between timestamps are meaningful.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Timestamp(u64);

impl Timestamp {
    pub const ZERO: Self = Self(0);

    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }

    pub const fn from_millis(millis: u64) -> Self {
        Self(millis.saturating_mul(1_000))
    }

    pub const fn as_micros(self) -> u64 {
        self.0
    }

    /// Time elapsed since `earlier`, or zero if `earlier` is actually later.
    pub const fn saturating_since(self, earlier: Self) -> Duration {
        Duration::from_micros(self.0.saturating_sub(earlier.0))
    }

    /// This timestamp advanced by `d`, saturating at the maximum representable time.
    #[must_use]
    pub fn saturating_add(self, d: Duration) -> Self {
        let micros = u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(micros))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_and_add_round_trip() {
        let t0 = Timestamp::from_millis(10);
        let t1 = t0.saturating_add(Duration::from_millis(250));
        assert_eq!(t1.saturating_since(t0), Duration::from_millis(250));
        assert_eq!(t0.saturating_since(t1), Duration::ZERO);
    }

    #[test]
    fn add_saturates() {
        let t = Timestamp::from_micros(u64::MAX - 1).saturating_add(Duration::from_secs(1));
        assert_eq!(t.as_micros(), u64::MAX);
    }
}
