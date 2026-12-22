//! The real-time source for [`Timestamp`]s produced by native backends.
//!
//! Contracts carry `Timestamp` (microseconds since an arbitrary origin) rather than
//! `Instant` so tests can script time. Native backends stamp events with [`now`], whose
//! origin is the first call in this process.

use std::sync::OnceLock;
use std::time::Instant;

use vardoger_core::Timestamp;

fn origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(Instant::now)
}

/// Monotonic time since the process's clock origin.
pub fn now() -> Timestamp {
    let micros = origin().elapsed().as_micros();
    Timestamp::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_monotonic() {
        let a = now();
        let b = now();
        assert!(b >= a);
    }
}
