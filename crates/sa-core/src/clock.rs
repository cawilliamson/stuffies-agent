//! the clock seam: the one place the process reads wall time or a monotonic instant.
//!
//! `clippy.toml` bans `Instant::now` and `SystemTime::now` everywhere else, so every time
//! read goes through here and the tests that care can reason about the functions using it.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// the current monotonic instant.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "the clock seam is the one place the monotonic clock is read"
)]
pub fn now() -> Instant {
    Instant::now()
}

/// the current wall clock.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "the clock seam is the one place the wall clock is read"
)]
pub fn system_now() -> SystemTime {
    SystemTime::now()
}

/// the current unix time in whole seconds.
#[must_use]
pub fn now_seconds() -> i64 {
    unix_seconds(system_now())
}

/// the current unix time in nanoseconds since the epoch.
#[must_use]
pub fn now_nanos() -> u128 {
    system_now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos())
}

/// whole seconds since the unix epoch for `at`, saturating at the epoch and `i64::MAX`.
#[must_use]
pub fn unix_seconds(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    })
}
