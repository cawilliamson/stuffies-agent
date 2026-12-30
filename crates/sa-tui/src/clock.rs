//! the clock seam: the one place the tui reads wall time or a monotonic instant.
//!
//! `clippy.toml` bans `Instant::now` and `SystemTime::now` elsewhere, so every time read
//! goes through here.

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

/// the current unix time in whole seconds.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "the clock seam is the one place the wall clock is read"
)]
pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}
